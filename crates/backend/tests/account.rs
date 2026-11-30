//! Аккаунт: сеансы, смена пароля, удаление.
mod common;

use axum::http::{Method, StatusCode};
use common::*;
use serde_json::json;

#[tokio::test]
async fn sessions_list_and_revoke() {
    let t = setup().await;
    let (a, _) = t.user("neo").await;
    let b = t.login("neo", "password123").await;
    let (s, v) = t.call(Method::GET, "/auth/sessions", Some(&a), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let list: Vec<proto::SessionInfo> = serde_json::from_value(v).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list.iter().filter(|x| x.current).count(), 1);
    let other = list.iter().find(|x| !x.current).unwrap().id.clone();
    // текущий завершить нельзя
    let cur = list.iter().find(|x| x.current).unwrap().id.clone();
    assert_eq!(t.call(Method::DELETE, &format!("/auth/sessions/{cur}"), Some(&a), None).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(t.call(Method::DELETE, &format!("/auth/sessions/{other}"), Some(&a), None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(t.call(Method::GET, "/me", Some(&b), None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(t.call(Method::GET, "/me", Some(&a), None).await.0, StatusCode::OK);
    assert_eq!(t.call(Method::DELETE, &format!("/auth/sessions/{other}"), Some(&a), None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(t.call(Method::DELETE, "/auth/sessions/zzz", Some(&a), None).await.0, StatusCode::NOT_FOUND);
    // чужой сеанс завершить нельзя
    let (c, _) = t.user("trinity").await;
    assert_eq!(t.call(Method::DELETE, &format!("/auth/sessions/{cur}"), Some(&c), None).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn change_password() {
    let t = setup().await;
    let (a, _) = t.user("neo").await;
    let b = t.login("neo", "password123").await;
    let bad = t.call(Method::POST, "/auth/password", Some(&a), Some(json!({"old_password": "nope-nope", "new_password": "new-password-1"}))).await;
    assert_eq!(bad.0, StatusCode::UNAUTHORIZED);
    let short = t.call(Method::POST, "/auth/password", Some(&a), Some(json!({"old_password": "password123", "new_password": "x"}))).await;
    assert_eq!(short.0, StatusCode::UNPROCESSABLE_ENTITY);
    let ok = t.call(Method::POST, "/auth/password", Some(&a), Some(json!({"old_password": "password123", "new_password": "new-password-1"}))).await;
    assert_eq!(ok.0, StatusCode::NO_CONTENT);
    // этот сеанс жив, остальные закрыты
    assert_eq!(t.call(Method::GET, "/me", Some(&a), None).await.0, StatusCode::OK);
    assert_eq!(t.call(Method::GET, "/me", Some(&b), None).await.0, StatusCode::UNAUTHORIZED);
    t.login("neo", "new-password-1").await;
    let old = t.call(Method::POST, "/auth/login", None, Some(json!({"name": "neo", "password": "password123"}))).await;
    assert_eq!(old.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn delete_account_keeps_messages() {
    let t = setup().await;
    let admin = t.admin().await;
    let (neo, neo_id) = t.user("neo").await;
    let (trin, trin_id) = t.user("trinity").await;
    let srv = t.create_server(&admin, "S").await;
    t.add_member(srv.id, neo_id, 1).await;
    t.add_member(srv.id, trin_id, 1).await;
    let (s, v) = t.call(Method::POST, &format!("/servers/{}/channels", srv.id), Some(&admin), Some(json!({"name": "текст", "kind": "text"}))).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let ch = v["id"].as_i64().unwrap();
    let (s, _) = t.call(Method::POST, &format!("/channels/{ch}/messages"), Some(&neo), Some(json!({"content": "привет"}))).await;
    assert_eq!(s, StatusCode::CREATED);

    // неверный пароль
    assert_eq!(t.call(Method::POST, "/auth/delete", Some(&neo), Some(json!({"password": "wrong-pass"}))).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(t.call(Method::POST, "/auth/delete", Some(&neo), Some(json!({"password": "password123"}))).await.0, StatusCode::NO_CONTENT);
    assert_eq!(t.call(Method::GET, "/me", Some(&neo), None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(t.call(Method::POST, "/auth/login", None, Some(json!({"name": "neo", "password": "password123"}))).await.0, StatusCode::UNAUTHORIZED);

    // сообщение осталось, автор — «Удалённый пользователь»
    let (s, v) = t.call(Method::GET, &format!("/channels/{ch}/messages"), Some(&trin), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let m = &v.as_array().unwrap()[0];
    assert_eq!(m["content"], "привет");
    assert_eq!(m["author"]["name"], "Удалённый пользователь");
    // имя освободилось, а войти под «удалённым» нельзя
    assert_eq!(t.call(Method::POST, "/auth/login", None, Some(json!({"name": "Удалённый пользователь", "password": "!"}))).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn owner_and_last_admin_cannot_delete() {
    let t = setup().await;
    let admin = t.admin().await;
    // админ — владелец сервера №1 и единственный админ
    let (s, v) = t.call(Method::POST, "/auth/delete", Some(&admin), Some(json!({"password": "admin-password"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
}

/// Чужая запись между чтением и записью внутри удаления аккаунта не мешает удалению (WAL: SQLITE_BUSY_SNAPSHOT).
#[tokio::test]
async fn delete_account_survives_concurrent_write() {
    let mut d = setup_on_disk().await;
    let owner = d.t.user("okabe").await;
    let user = d.t.user("mayuri").await;
    let srv = d.t.create_server(&owner.0, "Лаб").await;
    d.t.add_member(srv.id, user.1, 0).await;
    let (code, v) = d.call_with_conflicts(Method::POST, "/auth/delete", &user.0, json!({"password": "password123"})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{v}");
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE id = ?").bind(user.1).fetch_one(&d.t.pool).await.unwrap();
    assert_eq!(left, 0);
    d.close().await;
}

/// Хэши паролей и число сеансов — чтобы проверить, что ничего не изменилось.
async fn credentials(t: &T) -> (Vec<(i64, String)>, i64) {
    let hashes = sqlx::query_as("SELECT id, password_hash FROM users ORDER BY id").fetch_all(&t.pool).await.unwrap();
    let sessions = sqlx::query_scalar("SELECT COUNT(*) FROM sessions").fetch_one(&t.pool).await.unwrap();
    (hashes, sessions)
}

async fn login_status(t: &T, name: &str, password: &str) -> StatusCode {
    t.call(Method::POST, "/auth/login", None, Some(json!({"name": name, "password": password}))).await.0
}

#[tokio::test]
async fn reset_password_changes_password_and_ends_sessions() {
    let t = setup().await;
    let (a, _) = t.user("Иван").await;
    let b = t.login("Иван", "password123").await;
    let (neo, _) = t.user("neo").await;
    let r = backend::reset_password(&t.pool, " иван ").await.unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(r.name, "Иван", "ник — как в базе: для входа нужен именно он");
    for tok in [&a, &b] {
        assert_eq!(t.call(Method::GET, "/me", Some(tok), None).await.0, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(t.call(Method::GET, "/me", Some(&neo), None).await.0, StatusCode::OK, "чужой сеанс цел");
    assert_eq!(login_status(&t, "Иван", "password123").await, StatusCode::UNAUTHORIZED);
    assert_eq!(login_status(&t, "Иван", &r.password).await, StatusCode::OK);
    assert_eq!(login_status(&t, "neo", "password123").await, StatusCode::OK);
}

#[tokio::test]
async fn reset_password_exact_name_wins() {
    let t = setup().await;
    // такие пары могли появиться раньше: UNIQUE в базе не различает регистр только у латиницы
    t.user("Иван").await;
    t.user("иван").await;
    let before = credentials(&t).await;
    let e = backend::reset_password(&t.pool, "ИВАН").await.err().expect("подходят двое").to_string();
    assert!(e.contains("«Иван»") && e.contains("«иван»"), "{e}");
    assert_eq!(credentials(&t).await, before);

    let r = backend::reset_password(&t.pool, "иван").await.unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(r.name, "иван");
    assert_eq!(login_status(&t, "иван", &r.password).await, StatusCode::OK);
    assert_eq!(login_status(&t, "Иван", "password123").await, StatusCode::OK, "второй не тронут");
}

#[tokio::test]
async fn reset_password_refuses_unknown_and_deleted() {
    let t = setup().await;
    t.user("neo").await;
    let before = credentials(&t).await;
    assert_eq!(before.0[0].0, 0, "«Удалённый пользователь» есть в базе");
    for name in ["nobody", "", "Удалённый пользователь", "удалённый пользователь"] {
        assert!(backend::reset_password(&t.pool, name).await.is_err(), "{name:?}");
    }
    assert_eq!(credentials(&t).await, before);
}

#[tokio::test]
async fn reset_password_rolls_back() {
    let t = setup().await;
    let (a, _) = t.user("neo").await;
    let before = credentials(&t).await;
    sqlx::query("CREATE TRIGGER no_delete BEFORE DELETE ON sessions BEGIN SELECT RAISE(ABORT, 'сбой'); END").execute(&t.pool).await.unwrap();
    assert!(backend::reset_password(&t.pool, "neo").await.is_err());
    assert_eq!(credentials(&t).await, before, "сеансы не удалились — пароль прежний");
    assert_eq!(t.call(Method::GET, "/me", Some(&a), None).await.0, StatusCode::OK);
}

#[tokio::test]
async fn reset_password_works_for_admin() {
    let t = setup().await;
    let a = t.admin().await;
    let r = backend::reset_password(&t.pool, "admin").await.unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(t.call(Method::GET, "/me", Some(&a), None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(login_status(&t, "admin", &r.password).await, StatusCode::OK);
}

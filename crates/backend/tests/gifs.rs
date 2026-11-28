//! GIF без ключа Klipy: запросы отвечают понятной ошибкой, ничего наружу не уходит.
mod common;

use axum::http::{Method, StatusCode};
use common::*;
use serde_json::json;

fn png() -> Vec<u8> {
    include_bytes!("../../client/assets/icon-32.png").to_vec()
}

const GIF_URL: &str = "https://static.klipy.com/ii/x/cat.gif";

#[tokio::test]
async fn no_attach_files_blocks_upload_not_gif() {
    let k = backend::gifs::Klipy::with_base("key", "http://127.0.0.1:1");
    k.seed_media(GIF_URL, axum::body::Bytes::from(png()), "image/gif");
    let t = setup_with_klipy(k).await;
    let (owner, _) = t.user("owner").await;
    let (member, member_uid) = t.user("member").await;
    let srv = t.create_server(&owner, "Лаб").await;
    t.add_member(srv.id, member_uid, 0).await;
    let (_, v) = t.call(Method::GET, &format!("/servers/{}/channels", srv.id), Some(&owner), None).await;
    let list: proto::ChannelLayout = serde_json::from_value(v).unwrap();
    let text = list.channels.iter().find(|c| c.kind == proto::ChannelKind::Text).unwrap().id;
    let (_, v) = t.call(Method::GET, &format!("/servers/{}/roles", srv.id), Some(&owner), None).await;
    let roles: Vec<proto::Role> = serde_json::from_value(v).unwrap();
    let rid = roles.iter().find(|r| r.is_everyone).unwrap().id;
    let (st, v) = t.call(Method::PATCH, &format!("/servers/{}/roles/{rid}", srv.id), Some(&owner), Some(json!({"permissions": proto::perm::EVERYONE_DEFAULT & !proto::perm::ATTACH_FILES}))).await;
    assert_eq!(st, StatusCode::OK, "{v}");

    let send = |body: serde_json::Value| send_to(&t, &member, text, body);
    // своя картинка — 403 (и сообщение не создаётся)
    let (st, v, _, _) = t.call_raw(Method::POST, "/uploads", Some(&member), png()).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let up = v["id"].as_i64().unwrap();
    let (st, v) = send(json!({"content": "", "attachments": [up]})).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    // гифка из поиска — можно
    let (st, v) = t.call(Method::POST, "/gifs/attach", Some(&member), Some(json!({"url": GIF_URL}))).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["name"], "gif.gif");
    let gif = v["id"].as_i64().unwrap();
    let (st, v) = send(json!({"content": "", "attachments": [gif]})).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    // смесь гифки и своей картинки — 403
    let (_, v) = t.call(Method::POST, "/gifs/attach", Some(&member), Some(json!({"url": GIF_URL}))).await;
    let gif2 = v["id"].as_i64().unwrap();
    let (st, _) = send(json!({"content": "", "attachments": [gif2, up]})).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    // стикер — можно
    let (st, v) = send(json!({"content": "", "sticker": "cat-hello"})).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    // чужой адрес не принимается
    let (st, _) = t.call(Method::POST, "/gifs/attach", Some(&member), Some(json!({"url": "https://evil.test/a.gif"}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
}

async fn send_to(t: &T, tok: &str, channel: i64, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
    t.call(Method::POST, &format!("/channels/{channel}/messages"), Some(tok), Some(body)).await
}

#[tokio::test]
async fn gifs_disabled_without_key() {
    let t = setup().await;
    let (tok, _) = t.user("neo").await;
    for (m, uri, body) in [
        (Method::GET, "/gifs/search?q=cat", None),
        (Method::GET, "/gifs/media?u=https://static.klipy.com/a.jpg", None),
        (Method::POST, "/gifs/attach", Some(json!({"url": "https://static.klipy.com/a.gif"}))),
    ] {
        let (s, v) = t.call(m, uri, Some(&tok), body).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{uri}: {v}");
        assert!(err(&v).contains("bad_request"), "{v}");
    }
    // без входа — 401
    assert_eq!(t.call(Method::GET, "/gifs/search", None, None).await.0, StatusCode::UNAUTHORIZED);
}

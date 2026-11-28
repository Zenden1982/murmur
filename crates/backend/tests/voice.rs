//! Присутствие в голосе: вебхуки LiveKit, сверка, `GET /servers/{id}/voice` (фаза 9.1).

mod common;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use base64::Engine;
use common::*;
use http_body_util::BodyExt;
use livekit_api::access_token::AccessToken;
use proto::{VoiceRoster, perm};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

fn signed(body: &str, secret: &str) -> String {
    let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(body.as_bytes()));
    AccessToken::with_api_key(LK_KEY, secret).with_sha256(&hash).to_jwt().unwrap()
}

async fn hook_with(t: &T, body: String, secret: &str) -> StatusCode {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/livekit/webhook")
        .header(header::AUTHORIZATION, signed(&body, secret))
        .header(header::CONTENT_TYPE, "application/webhook+json")
        .body(Body::from(body))
        .unwrap();
    let resp = t.app.clone().oneshot(req).await.unwrap();
    let s = resp.status();
    let _ = resp.into_body().collect().await;
    s
}

async fn hook(t: &T, event: &str, room: &str, identity: &str, sid: &str) {
    let body = format!(r#"{{"event":"{event}","room":{{"name":"{room}"}},"participant":{{"identity":"{identity}","sid":"{sid}"}}}}"#);
    assert_eq!(hook_with(t, body, LK_SECRET).await, StatusCode::OK);
}

async fn voice_of(t: &T, tok: &str, server: i64) -> Vec<VoiceRoster> {
    let (s, v) = t.call(Method::GET, &format!("/servers/{server}/voice"), Some(tok), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

/// Настоящий голосовой канал сервера (создаётся вместе с сервером): (комната, id канала).
async fn voice_room(t: &T, server: i64) -> (String, i64) {
    let ch: i64 = sqlx::query_scalar("SELECT id FROM channels WHERE server_id = ? AND kind = 'voice' ORDER BY id LIMIT 1")
        .bind(server)
        .fetch_one(&t.state.inner.db)
        .await
        .unwrap();
    (format!("srv-{server}-ch-{ch}"), ch)
}

#[tokio::test]
async fn webhook_bad_signature_401() {
    let t = setup().await;
    let body = r#"{"event":"participant_joined","room":{"name":"srv-1-ch-2"},"participant":{"identity":"5","sid":"PA_1"}}"#.to_string();
    assert_eq!(hook_with(&t, body, "другой-секрет-другой-секрет-другой-0000").await, StatusCode::UNAUTHORIZED);
    let req = Request::builder().method(Method::POST).uri("/livekit/webhook").body(Body::from("{}")).unwrap();
    assert_eq!(t.app.clone().oneshot(req).await.unwrap().status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn webhook_join_leave_updates_roster() {
    let t = setup().await;
    let (tok, me) = t.user("okabe").await;
    let srv = t.create_server(&tok, "Лаб").await;
    let (room, ch) = voice_room(&t, srv.id).await;
    hook(&t, "participant_joined", &room, &me.to_string(), "PA_1").await;
    assert_eq!(voice_of(&t, &tok, srv.id).await, vec![VoiceRoster { channel_id: ch, user_ids: vec![me] }]);
    hook(&t, "participant_left", &room, &me.to_string(), "PA_1").await;
    assert!(voice_of(&t, &tok, srv.id).await.is_empty());
    // чужие комнаты и мусор игнорируются без ошибок
    hook(&t, "participant_joined", "ch-7", "1", "PA_2").await;
    hook(&t, "participant_joined", &room, "бот", "PA_3").await;
    hook(&t, "track_published", &room, &me.to_string(), "PA_1").await;
    assert!(voice_of(&t, &tok, srv.id).await.is_empty());
}

#[tokio::test]
async fn left_before_joined_and_duplicates() {
    let t = setup().await;
    let (tok, me) = t.user("okabe").await;
    let srv = t.create_server(&tok, "Лаб").await;
    let (room, _) = voice_room(&t, srv.id).await;
    let id = me.to_string();
    hook(&t, "participant_left", &room, &id, "PA_1").await;
    hook(&t, "participant_joined", &room, &id, "PA_2").await;
    hook(&t, "participant_joined", &room, &id, "PA_2").await;
    assert_eq!(voice_of(&t, &tok, srv.id).await[0].user_ids, vec![me]);
    // переподключение: новый sid вошёл раньше, чем ушёл старый — человек остаётся
    hook(&t, "participant_joined", &room, &id, "PA_3").await;
    hook(&t, "participant_left", &room, &id, "PA_2").await;
    assert_eq!(voice_of(&t, &tok, srv.id).await[0].user_ids, vec![me]);
    hook(&t, "room_finished", &room, "", "").await;
    assert!(voice_of(&t, &tok, srv.id).await.is_empty());
}

#[tokio::test]
async fn reconcile_fixes_missed_left() {
    let t = setup().await;
    let (tok, me) = t.user("okabe").await;
    let srv = t.create_server(&tok, "Лаб").await;
    let (room, _) = voice_room(&t, srv.id).await;
    hook(&t, "participant_joined", &room, &me.to_string(), "PA_1").await;
    // вебхук о выходе потерялся; LiveKit говорит, что комната пуста
    backend::voice::reconcile(&t.state).await.unwrap();
    assert!(voice_of(&t, &tok, srv.id).await.is_empty());
}

#[tokio::test]
async fn voice_requires_membership() {
    let t = setup().await;
    let (tok, _) = t.user("okabe").await;
    let (other, _) = t.user("suzuha").await;
    let srv = t.create_server(&tok, "Лаб").await;
    let (s, _) = t.call(Method::GET, &format!("/servers/{}/voice", srv.id), Some(&other), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn webhook_join_without_access_is_kicked() {
    let t = setup().await;
    let (tok, me) = t.user("okabe").await;
    let (_, stranger) = t.user("suzuha").await; // не участник сервера (токен у него мог остаться с прошлых времён)
    let srv = t.create_server(&tok, "Лаб").await;
    let (room, _) = voice_room(&t, srv.id).await;
    hook(&t, "participant_joined", &room, &stranger.to_string(), "PA_9").await;
    assert!(voice_of(&t, &tok, srv.id).await.is_empty(), "чужой не должен попасть в состав");
    hook(&t, "participant_joined", &room, &me.to_string(), "PA_1").await;
    assert_eq!(voice_of(&t, &tok, srv.id).await[0].user_ids, vec![me]);
    // канала нет — в комнате делать нечего
    hook(&t, "participant_joined", &format!("srv-{}-ch-99999", srv.id), &me.to_string(), "PA_2").await;
    assert_eq!(voice_of(&t, &tok, srv.id).await.len(), 1);
}

// ---------------------------------------------------------------- права голоса (роли, этап 1)

async fn everyone_role(t: &T, owner: &str, server: i64) -> i64 {
    let (s, v) = t.call(Method::GET, &format!("/servers/{server}/roles"), Some(owner), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let rs: Vec<proto::Role> = serde_json::from_value(v).unwrap();
    rs.into_iter().find(|r| r.is_everyone).unwrap().id
}

async fn set_role_perms(t: &T, owner: &str, server: i64, role: i64, perms: u32) {
    let (s, v) =
        t.call(Method::PATCH, &format!("/servers/{server}/roles/{role}"), Some(owner), Some(serde_json::json!({"permissions": perms}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

async fn join(t: &T, tok: &str, ch: i64) -> (StatusCode, serde_json::Value) {
    t.call(Method::POST, &format!("/channels/{ch}/join"), Some(tok), None).await
}

fn grants_of(v: serde_json::Value) -> livekit_api::access_token::VideoGrants {
    let j: proto::JoinResponse = serde_json::from_value(v).unwrap();
    livekit_api::access_token::TokenVerifier::with_api_key(LK_KEY, LK_SECRET).verify(&j.livekit_token).unwrap().video
}

/// Источники, выставленные человеку последним вызовом set_sources.
fn last_sources(t: &T, room: &str, uid: i64) -> Option<Vec<String>> {
    t.rooms.sources().into_iter().rev().find(|(r, i, _)| r == room && *i == uid.to_string()).map(|(_, _, s)| s)
}

#[tokio::test]
async fn join_requires_connect() {
    let t = setup().await;
    let (owner, _) = t.user("okabe").await;
    let (tok, uid) = t.user("mayuri").await;
    let srv = t.create_server(&owner, "Лаб").await;
    t.add_member(srv.id, uid, 0).await;
    let (_, ch) = voice_room(&t, srv.id).await;
    assert_eq!(join(&t, &tok, ch).await.0, StatusCode::OK);
    let everyone = everyone_role(&t, &owner, srv.id).await;
    set_role_perms(&t, &owner, srv.id, everyone, perm::EVERYONE_DEFAULT & !perm::CONNECT).await;
    assert_eq!(join(&t, &tok, ch).await.0, StatusCode::FORBIDDEN);
    assert_eq!(join(&t, &owner, ch).await.0, StatusCode::OK, "владельцу — всё");
}

#[tokio::test]
async fn token_without_media_perms_cannot_publish() {
    let t = setup().await;
    let (owner, _) = t.user("okabe").await;
    let (tok, uid) = t.user("mayuri").await;
    let srv = t.create_server(&owner, "Лаб").await;
    t.add_member(srv.id, uid, 0).await;
    let (_, ch) = voice_room(&t, srv.id).await;
    let everyone = everyone_role(&t, &owner, srv.id).await;
    set_role_perms(&t, &owner, srv.id, everyone, perm::CONNECT).await;
    let (s, v) = join(&t, &tok, ch).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let g = grants_of(v);
    assert_eq!(g.can_publish, Some(false));
    assert!(g.can_publish_sources.is_empty());
    assert_eq!(g.can_subscribe, Some(true), "слушать можно");
    set_role_perms(&t, &owner, srv.id, everyone, perm::CONNECT | perm::SPEAK).await;
    let g = grants_of(join(&t, &tok, ch).await.1);
    assert_eq!(g.can_publish, Some(true));
    assert_eq!(g.can_publish_sources, vec!["microphone".to_string()]);
    let g = grants_of(join(&t, &owner, ch).await.1);
    assert_eq!(g.can_publish_sources, ["microphone", "camera", "screen_share", "screen_share_audio"].map(String::from).to_vec());
}

#[tokio::test]
async fn losing_connect_kicks_from_voice() {
    let t = setup().await;
    let (owner, oid) = t.user("okabe").await;
    let (_, uid) = t.user("mayuri").await;
    let srv = t.create_server(&owner, "Лаб").await;
    t.add_member(srv.id, uid, 0).await;
    let (room, _) = voice_room(&t, srv.id).await;
    let everyone = everyone_role(&t, &owner, srv.id).await;
    // голос — только у роли «Голос»
    let (s, v) = t.call(Method::POST, &format!("/servers/{}/roles", srv.id), Some(&owner), Some(serde_json::json!({"name": "Голос"}))).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let voice_role: proto::Role = serde_json::from_value(v).unwrap();
    set_role_perms(&t, &owner, srv.id, voice_role.id, perm::CONNECT | perm::SPEAK).await;
    let set_roles = |ids: Vec<i64>| {
        let owner = owner.clone();
        let t = &t;
        async move {
            let (s, v) = t
                .call(Method::PUT, &format!("/servers/{}/members/{uid}/roles", srv.id), Some(&owner), Some(serde_json::json!({"role_ids": ids})))
                .await;
            assert_eq!(s, StatusCode::OK, "{v}");
        }
    };
    set_roles(vec![voice_role.id]).await;
    set_role_perms(&t, &owner, srv.id, everyone, perm::EVERYONE_DEFAULT & !perm::CONNECT).await;
    t.set_voice(&room, &[oid, uid]).await;
    assert!(t.removed().is_empty());
    // сняли роль → права войти больше нет → выкинут
    set_roles(vec![]).await;
    assert_eq!(t.removed(), vec![(room.clone(), uid.to_string())]);
    assert!(voice_of(&t, &owner, srv.id).await[0].user_ids == vec![oid]);
    // снова в голосе по роли; убрали CONNECT у самой роли → выкинут
    set_roles(vec![voice_role.id]).await;
    t.set_voice(&room, &[oid, uid]).await;
    set_role_perms(&t, &owner, srv.id, voice_role.id, perm::SPEAK).await;
    eventually("выкинут второй раз", || t.removed().len() == 2).await;
    assert_eq!(t.removed(), vec![(room.clone(), uid.to_string()), (room.clone(), uid.to_string())]);
}

#[tokio::test]
async fn perm_change_updates_sources() {
    let t = setup().await;
    let (owner, oid) = t.user("okabe").await;
    let (_, uid) = t.user("mayuri").await;
    let srv = t.create_server(&owner, "Лаб").await;
    t.add_member(srv.id, uid, 0).await;
    let (room, _) = voice_room(&t, srv.id).await;
    t.set_voice(&room, &[oid, uid]).await;
    let everyone = everyone_role(&t, &owner, srv.id).await;
    set_role_perms(&t, &owner, srv.id, everyone, perm::EVERYONE_DEFAULT & !perm::STREAM).await;
    eventually("источники выставлены обоим", || last_sources(&t, &room, uid).is_some() && last_sources(&t, &room, oid).is_some()).await;
    assert_eq!(last_sources(&t, &room, uid), Some(vec!["microphone".to_string(), "camera".to_string()]));
    assert_eq!(
        last_sources(&t, &room, oid),
        Some(["microphone", "camera", "screen_share", "screen_share_audio"].map(String::from).to_vec()),
        "владельцу стрим остаётся"
    );
    assert!(t.removed().is_empty(), "CONNECT остался — никого не выкидываем");
}

#[tokio::test]
async fn webhook_join_without_connect_removed() {
    let t = setup().await;
    let (owner, oid) = t.user("okabe").await;
    let (_, uid) = t.user("mayuri").await;
    let srv = t.create_server(&owner, "Лаб").await;
    t.add_member(srv.id, uid, 0).await;
    let (room, _) = voice_room(&t, srv.id).await;
    let everyone = everyone_role(&t, &owner, srv.id).await;
    set_role_perms(&t, &owner, srv.id, everyone, perm::EVERYONE_DEFAULT & !perm::CONNECT).await;
    // токен выдан до снятия права
    hook(&t, "participant_joined", &room, &uid.to_string(), "PA_7").await;
    assert!(voice_of(&t, &owner, srv.id).await.is_empty());
    assert_eq!(t.removed(), vec![(room.clone(), uid.to_string())]);
    hook(&t, "participant_joined", &room, &oid.to_string(), "PA_1").await;
    assert_eq!(voice_of(&t, &owner, srv.id).await[0].user_ids, vec![oid]);
}

#[tokio::test]
async fn transfer_refreshes_voice_rights_of_both() {
    let t = setup().await;
    let (owner, oid) = t.user("okabe").await;
    let (_, uid) = t.user("mayuri").await;
    let srv = t.create_server(&owner, "Лаб").await;
    t.add_member(srv.id, uid, 0).await;
    let (room, _) = voice_room(&t, srv.id).await;
    let everyone = everyone_role(&t, &owner, srv.id).await;
    t.set_voice(&room, &[oid, uid]).await;
    set_role_perms(&t, &owner, srv.id, everyone, perm::CONNECT).await;
    eventually("права после смены @everyone", || last_sources(&t, &room, uid).is_some()).await;
    assert_eq!(last_sources(&t, &room, uid), Some(vec![]), "только слушать");
    let (s, v) = t.call(Method::POST, &format!("/servers/{}/transfer", srv.id), Some(&owner), Some(serde_json::json!({"user_id": uid}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        last_sources(&t, &room, uid),
        Some(["microphone", "camera", "screen_share", "screen_share_audio"].map(String::from).to_vec()),
        "новому владельцу — всё"
    );
    assert_eq!(last_sources(&t, &room, oid), Some(vec![]), "прежнему — по его ролям (только @everyone)");
}

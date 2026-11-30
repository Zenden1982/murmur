//! Присутствие в голосе: вебхуки LiveKit, сверка, `GET /servers/{id}/voice` (фаза 9.1).

mod common;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use backend::access::{self, Object};
use common::*;
use proto::{AccessTarget, VoiceRoster, perm};
use tower::ServiceExt;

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
    set_role_perms(&t, &owner, srv.id, everyone, perm::VIEW_CHANNEL | perm::CONNECT).await;
    let (s, v) = join(&t, &tok, ch).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let g = grants_of(v);
    assert_eq!(g.can_publish, Some(false));
    assert!(g.can_publish_sources.is_empty());
    assert_eq!(g.can_subscribe, Some(true), "слушать можно");
    set_role_perms(&t, &owner, srv.id, everyone, perm::VIEW_CHANNEL | perm::CONNECT | perm::SPEAK).await;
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
    eventually("выкинут первый раз", || t.removed().len() == 1).await;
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
    set_role_perms(&t, &owner, srv.id, everyone, perm::VIEW_CHANNEL | perm::CONNECT).await;
    eventually("права после смены @everyone", || last_sources(&t, &room, uid).is_some()).await;
    assert_eq!(last_sources(&t, &room, uid), Some(vec![]), "только слушать");
    let (s, v) = t.call(Method::POST, &format!("/servers/{}/transfer", srv.id), Some(&owner), Some(serde_json::json!({"user_id": uid}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    eventually("новому владельцу — всё", || {
        last_sources(&t, &room, uid) == Some(["microphone", "camera", "screen_share", "screen_share_audio"].map(String::from).to_vec())
    })
    .await;
    eventually("права прежнего владельца пересчитаны", || last_sources(&t, &room, oid).is_some_and(|s| s.is_empty())).await;
    assert_eq!(last_sources(&t, &room, oid), Some(vec![]), "прежнему — по его ролям (только @everyone)");
}

// ---------------------------------------------------------------- права в каждом канале (роли, этап 2)

/// Владелец и участник сидят в двух голосовых каналах сразу: (сервер, владелец, участник, [(комната, канал); 2]).
async fn two_rooms(t: &T) -> (i64, (String, i64), (String, i64), [(String, i64); 2]) {
    let (owner, user) = (t.user("okabe").await, t.user("mayuri").await);
    let srv = t.create_server(&owner.0, "Лаб").await.id;
    t.add_member(srv, user.1, 0).await;
    let (_, v) = t.call(Method::POST, &format!("/servers/{srv}/channels"), Some(&owner.0), Some(serde_json::json!({"name": "второй", "kind": "voice"}))).await;
    let second = v["id"].as_i64().unwrap();
    let rooms = [voice_room(t, srv).await, (format!("srv-{srv}-ch-{second}"), second)];
    for (room, _) in &rooms {
        t.set_voice(room, &[owner.1, user.1]).await;
    }
    (srv, owner, user, rooms)
}

/// Кто сейчас в комнате по данным LiveKit.
fn inside(t: &T, room: &str) -> Vec<String> {
    t.rooms.listing.lock().unwrap().iter().find(|(r, _)| r == room).map(|(_, ids)| ids.clone()).unwrap_or_default()
}

#[tokio::test]
async fn refresh_uses_each_channel() {
    let t = setup().await;
    let (srv, owner, user, [(r1, _), (r2, c2)]) = two_rooms(&t).await;
    set_row(&t, Object::Channel(c2), AccessTarget::User(user.1), 0, perm::SPEAK | perm::STREAM).await;
    access::changed(&t.state, srv).await;
    let all = || Some(["microphone", "camera", "screen_share", "screen_share_audio"].map(String::from).to_vec());
    eventually("права выставлены в обеих комнатах обоим", || {
        [&r1, &r2].iter().all(|r| last_sources(&t, r, user.1).is_some() && last_sources(&t, r, owner.1).is_some())
    })
    .await;
    assert_eq!(last_sources(&t, &r1, user.1), all());
    assert_eq!(last_sources(&t, &r2, user.1), Some(vec!["camera".to_string()]));
    assert_eq!((last_sources(&t, &r1, owner.1), last_sources(&t, &r2, owner.1)), (all(), all()));
    assert!(t.removed().is_empty());
    // нет CONNECT только во втором — выкинут только оттуда
    set_row(&t, Object::Channel(c2), AccessTarget::User(user.1), 0, perm::CONNECT).await;
    access::changed(&t.state, srv).await;
    eventually("выкинут из второго", || !t.removed().is_empty()).await;
    assert_eq!(t.removed(), vec![(r2.clone(), user.1.to_string())]);
}

#[tokio::test]
async fn losing_view_kicks() {
    let t = setup().await;
    let (srv, owner, user, [(r1, c1), (r2, _)]) = two_rooms(&t).await;
    set_row(&t, Object::Channel(c1), AccessTarget::User(user.1), perm::CONNECT, perm::VIEW_CHANNEL).await;
    access::changed(&t.state, srv).await;
    eventually("выкинут", || !t.removed().is_empty()).await;
    eventually("второй канал пересчитан", || last_sources(&t, &r2, user.1).is_some()).await;
    assert_eq!(t.removed(), vec![(r1.clone(), user.1.to_string())], "CONNECT без VIEW_CHANNEL не считается");
    assert_eq!(voice_of(&t, &owner.0, srv).await[0].user_ids, vec![owner.1]);
    // удалил аккаунт — выкинут отовсюду
    assert_eq!(
        t.call(Method::POST, "/auth/delete", Some(&user.0), Some(serde_json::json!({"password": "password123"}))).await.0,
        StatusCode::NO_CONTENT
    );
    eventually("выкинут и из второго", || t.removed().contains(&(r2.clone(), user.1.to_string()))).await;
}

#[tokio::test]
async fn refreshes_run_in_order() {
    let t = setup().await;
    let (srv, _, user, [(r1, c1), (r2, _)]) = two_rooms(&t).await;
    // в голосе только тот, чьи права меняются: задержка должна достаться именно его первому запросу
    t.set_voice(&r1, &[user.1]).await;
    t.set_voice(&r2, &[]).await;
    let me = AccessTarget::User(user.1);
    t.rooms.slow_sources.store(1, std::sync::atomic::Ordering::SeqCst);
    // первый пересчёт застревает в LiveKit со старыми правами, права меняются, идёт второй
    access::changed(&t.state, srv).await;
    eventually("первый пересчёт начался", || t.rooms.slow_sources.load(std::sync::atomic::Ordering::SeqCst) == 0).await;
    set_row(&t, Object::Channel(c1), me, 0, perm::SPEAK | perm::CAMERA | perm::STREAM).await;
    access::changed(&t.state, srv).await;
    assert!(t.rooms.sources().is_empty(), "раскладки не ждут LiveKit");
    eventually("оба пересчёта закончились", || t.rooms.sources().len() == 2).await;
    assert_eq!(t.rooms.sources()[0].2.len(), 4, "первый пересчёт шёл ещё со старыми правами");
    assert_eq!(last_sources(&t, &r1, user.1), Some(vec![]), "последними — новые права");
}

#[tokio::test]
async fn reconcile_kicks_without_access() {
    let t = setup().await;
    let (_, owner, user, [(r1, c1), (r2, _)]) = two_rooms(&t).await;
    let uid = user.1.to_string();
    // доступ снят прямо в базе, состав комнат не менялся; LiveKit на первый запрос отвечает ошибкой
    set_row(&t, Object::Channel(c1), AccessTarget::User(user.1), 0, perm::VIEW_CHANNEL).await;
    t.rooms.fail_remove.store(1, std::sync::atomic::Ordering::SeqCst);
    backend::voice::reconcile(&t.state).await.unwrap();
    assert!(t.removed().is_empty());
    assert_eq!(inside(&t, &r1), vec![owner.1.to_string(), uid.clone()], "ошибка LiveKit — человек ещё в комнате");
    backend::voice::reconcile(&t.state).await.unwrap();
    assert_eq!(t.removed(), vec![(r1.clone(), uid.clone())], "следующая сверка его выкинула");
    assert_eq!(inside(&t, &r1), vec![owner.1.to_string()]);
    assert_eq!(inside(&t, &r2).len(), 2, "во втором канале доступ есть");
}

#[tokio::test]
async fn reconcile_kicks_strangers_and_from_missing_channel() {
    let t = setup().await;
    let (srv, owner, _, [(r1, _), _]) = two_rooms(&t).await;
    let (stranger, gone) = (t.user("suzuha").await.1, format!("srv-{srv}-ch-99999"));
    let no_server = "srv-99999-ch-1".to_string();
    t.set_voice(&r1, &[owner.1, stranger]).await;
    t.set_voice(&gone, &[owner.1]).await;
    t.set_voice(&no_server, &[owner.1]).await;
    let own = owner.1.to_string();
    assert_eq!(t.removed(), vec![(r1, stranger.to_string()), (gone, own.clone()), (no_server, own)]);
}

/// Токен выдан до запрета: права применяются, как только человек вошёл (и при каждом новом входе).
#[tokio::test]
async fn joining_applies_current_rights() {
    let s = stage().await;
    let (room, uid) = (s.room(s.voice), s.user.1);
    let token = grants_of(s.join(&s.user.0, s.voice).await.1);
    assert!(token.can_publish_sources.contains(&"microphone".to_string()));
    set_row(&s.t, Object::Channel(s.voice), AccessTarget::User(uid), 0, perm::SPEAK).await;
    for (n, sid) in [(1, "PA_1"), (2, "PA_2")] {
        hook(&s.t, "participant_joined", &room, &uid.to_string(), sid).await;
        eventually("права применены после входа", || s.t.rooms.sources().len() == n).await;
        assert_eq!(last_sources(&s.t, &room, uid), Some(["camera", "screen_share", "screen_share_audio"].map(String::from).to_vec()));
    }
    assert!(s.t.removed().is_empty());
}

/// Доступ сняли после проверки в вебхуке: до записи в состав или пока проверка после входа ждёт своей очереди.
#[tokio::test]
async fn access_lost_while_joining_kicks() {
    let s = stage().await;
    let (room, uid) = (s.room(s.voice), s.user.1);
    let (obj, me) = (Object::Channel(s.voice), AccessTarget::User(uid));
    set_row(&s.t, obj, me, 0, perm::VIEW_CHANNEL).await;
    backend::voice::joined(&s.t.state, &room, uid, "PA_1");
    eventually("выкинут", || s.t.removed().len() == 1).await;
    assert!(s.rosters(&s.owner.0).await.is_empty());

    set_row(&s.t, obj, me, 0, 0).await;
    let lock = s.t.state.inner.voice_locks.of(s.srv);
    let turn = lock.lock().await;
    hook(&s.t, "participant_joined", &room, &uid.to_string(), "PA_2").await;
    assert_eq!(s.rosters(&s.owner.0).await[0].user_ids, vec![uid], "вебхук его пропустил");
    set_row(&s.t, obj, me, 0, perm::CONNECT).await;
    assert_eq!(s.t.removed().len(), 1, "пока очередь занята, ничего не происходит");
    drop(turn);
    eventually("выкинут снова", || s.t.removed().len() == 2).await;
    assert_eq!(s.t.removed(), vec![(room.clone(), uid.to_string()); 2]);
    assert!(s.t.rooms.sources().is_empty());
}

/// Сверка повторяет только неудачные set_sources — и только пока человек в комнате.
#[tokio::test]
async fn reconcile_retries_only_failed_sources() {
    use std::sync::atomic::Ordering::SeqCst;
    let s = stage().await;
    let (room, rooms, state) = (s.room(s.voice), &s.t.rooms, &s.t.state);
    let set_listing = |ids: &[i64]| *rooms.listing.lock().unwrap() = vec![(room.clone(), ids.iter().map(|i| i.to_string()).collect())];
    let done = || rooms.sources().iter().map(|(_, id, _)| id.parse().unwrap()).collect::<Vec<i64>>();
    let fail = async |id: i64, sid: &str| {
        rooms.fail_sources.store(1, SeqCst);
        hook(&s.t, "participant_joined", &room, &id.to_string(), sid).await;
        eventually("запрос не удался", || rooms.fail_sources.load(SeqCst) == 0).await;
    };
    hook(&s.t, "participant_joined", &room, &s.owner.1.to_string(), "PA_1").await;
    eventually("права владельца применены", || done() == [s.owner.1]).await;
    fail(s.user.1, "PA_2").await;
    set_listing(&[s.owner.1, s.user.1]);
    // сверка не дошла до прав — неудача не забыта
    rooms.fail_list.store(1, SeqCst);
    assert!(backend::voice::reconcile(state).await.is_err());
    sqlx::query("ALTER TABLE channel_overwrites RENAME TO broken").execute(&s.t.pool).await.unwrap();
    backend::voice::reconcile(state).await.unwrap();
    sqlx::query("ALTER TABLE broken RENAME TO channel_overwrites").execute(&s.t.pool).await.unwrap();
    // и снова ошибка LiveKit — тоже
    rooms.fail_sources.store(1, SeqCst);
    backend::voice::reconcile(state).await.unwrap();
    assert_eq!((done(), rooms.fail_sources.load(SeqCst)), (vec![s.owner.1], 0));
    for _ in 0..2 {
        backend::voice::reconcile(state).await.unwrap();
        assert_eq!(done(), [s.owner.1, s.user.1], "повторён один раз, удачный — ни разу");
    }
    // вышел — повторять нечего, даже когда вернётся
    fail(s.user.1, "PA_3").await;
    set_listing(&[s.owner.1]);
    backend::voice::reconcile(state).await.unwrap();
    set_listing(&[s.owner.1, s.user.1]);
    backend::voice::reconcile(state).await.unwrap();
    assert_eq!(done().len(), 2);
}

/// База не ответила при проверке после входа — права применит следующая сверка.
#[tokio::test]
async fn reconcile_retries_after_db_error() {
    let s = stage().await;
    let (room, uid) = (s.room(s.voice), s.user.1);
    let lock = s.t.state.inner.voice_locks.of(s.srv);
    let turn = lock.lock().await;
    hook(&s.t, "participant_joined", &room, &uid.to_string(), "PA_1").await;
    sqlx::query("ALTER TABLE channel_overwrites RENAME TO broken").execute(&s.t.pool).await.unwrap();
    drop(turn);
    // очередь честная: раз блокировку получили мы, проверка после входа уже закончилась
    drop(lock.lock().await);
    assert!(s.t.rooms.sources().is_empty());
    sqlx::query("ALTER TABLE broken RENAME TO channel_overwrites").execute(&s.t.pool).await.unwrap();
    s.t.set_voice(&room, &[uid]).await;
    assert_eq!(s.t.rooms.sources().len(), 1);
    assert!(s.t.removed().is_empty());
}

/// Звонки в ЛС и групповые от прав серверов не зависят.
#[tokio::test]
async fn calls_are_not_refreshed() {
    let s = stage().await;
    for room in ["dm-900", "call-900"] {
        backend::voice::joined(&s.t.state, room, s.user.1, "PA_1");
    }
    let room = s.room(s.voice);
    hook(&s.t, "participant_joined", &room, &s.user.1.to_string(), "PA_2").await;
    eventually("права в канале сервера применены", || !s.t.rooms.sources().is_empty()).await;
    *s.t.rooms.listing.lock().unwrap() = ["dm-900", "call-900", &room].map(|r| (r.to_string(), vec![s.user.1.to_string()])).to_vec();
    backend::voice::reconcile(&s.t.state).await.unwrap();
    assert_eq!(s.t.rooms.sources().iter().map(|(r, ..)| r.clone()).collect::<Vec<_>>(), vec![room]);
    assert!(s.t.removed().is_empty());
    assert_eq!(s.t.state.inner.presence.roster("dm-900"), vec![s.user.1]);
}

/// LiveKit не отвечает: ответы и раскладки его не ждут, а в составе выкинутых уже нет.
#[tokio::test]
async fn hung_livekit_delays_nothing() {
    let s = stage().await;
    let second = s.channel("второй", "voice", None).await;
    s.t.set_voice(&s.room(s.voice), &[s.owner.1, s.user.1]).await;
    s.t.set_voice(&s.room(second), &[s.user.1, s.admin.1]).await;
    s.t.rooms.hang_remove.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut st = Stream::open(&s.t, &s.owner.0).await;
    let delete = async |uri: String| {
        let call = s.status(&s.owner.0, Method::DELETE, &uri, None);
        let code = tokio::time::timeout(std::time::Duration::from_secs(2), call).await;
        assert_eq!(code, Ok(StatusCode::NO_CONTENT), "ответ не ждёт LiveKit: {uri}");
    };
    delete(format!("/channels/{second}")).await;
    while !matches!(st.next().await, proto::ServerEvent::LayoutChanged { layout, .. } if layout.channels.iter().all(|c| c.id != second)) {}
    assert!(s.t.state.inner.presence.roster(&s.room(second)).is_empty());

    delete(format!("/servers/{}/members/{}", s.srv, s.user.1)).await;
    while !matches!(st.next().await, proto::ServerEvent::LayoutChanged { .. }) {}
    assert_eq!(s.rosters(&s.owner.0).await, vec![VoiceRoster { channel_id: s.voice, user_ids: vec![s.owner.1] }]);

    delete(format!("/servers/{}", s.srv)).await;
    while st.next().await != (proto::ServerEvent::ServerRemoved { server_id: s.srv }) {}
    assert!(s.t.state.inner.presence.roster(&s.room(s.voice)).is_empty());
}

#[tokio::test]
async fn reconcile_keeps_everyone_on_db_error() {
    let t = setup().await;
    let (srv, owner, user, [(r1, c1), _]) = two_rooms(&t).await;
    set_row(&t, Object::Channel(c1), AccessTarget::User(user.1), 0, perm::CONNECT).await;
    sqlx::query("ALTER TABLE channel_overwrites RENAME TO broken").execute(&t.pool).await.unwrap();
    backend::voice::reconcile(&t.state).await.unwrap();
    access::changed(&t.state, srv).await;
    assert_eq!(inside(&t, &r1).len(), 2);
    assert!(t.removed().is_empty(), "сбой базы никого не выкидывает");
    // вход при ошибке базы закрыт
    hook(&t, "participant_joined", &r1, &owner.1.to_string(), "PA_5").await;
    assert_eq!(t.removed(), vec![(r1.clone(), owner.1.to_string())]);
    sqlx::query("ALTER TABLE broken RENAME TO channel_overwrites").execute(&t.pool).await.unwrap();
    backend::voice::reconcile(&t.state).await.unwrap();
    assert_eq!(t.removed().last(), Some(&(r1, user.1.to_string())), "следующая сверка проверила снова");
}

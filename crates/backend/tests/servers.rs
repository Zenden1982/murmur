//! Серверы, участники, роли, баны, приглашения (фаза 9.1).

mod common;

use axum::http::{Method, StatusCode};
use common::*;
use proto::{Member, Server, perm};
use serde_json::json;

/// Заголовок PNG нужного размера (сервер смотрит только на заголовок).
pub fn fake_png(w: u32, h: u32) -> Vec<u8> {
    if (w as u64) * (h as u64) <= 1_000_000 && w > 0 && h > 0 {
        let img = image::RgbaImage::from_fn(w, h, |x, y| image::Rgba([(x % 256) as u8, (y % 256) as u8, 90, 255]));
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
        return out;
    }
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.extend_from_slice(&13u32.to_be_bytes());
    v.extend_from_slice(b"IHDR");
    v.extend_from_slice(&w.to_be_bytes());
    v.extend_from_slice(&h.to_be_bytes());
    v.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    v.extend_from_slice(&[0u8; 64]);
    v
}

async fn servers_of(t: &T, tok: &str) -> Vec<Server> {
    let (s, v) = t.call(Method::GET, "/servers", Some(tok), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

#[tokio::test]
async fn create_server_makes_owner_and_default_channels() {
    let t = setup().await;
    let (tok, me) = t.user("okabe").await;
    let srv = t.create_server(&tok, "Лаборатория").await;
    assert_eq!(srv.owner_id, me);
    assert_eq!(srv.name, "Лаборатория");
    assert!(srv.my_role_ids.is_empty(), "у владельца нет ролей");
    assert_eq!(srv.my_role_id, srv.roles[0].id, "role_id владельца на проводе — высшая роль (для старых клиентов)");
    let chans: Vec<(String, String)> = sqlx::query_as("SELECT name, kind FROM channels WHERE server_id = ? ORDER BY position")
        .bind(srv.id).fetch_all(&t.pool).await.unwrap();
    assert_eq!(chans, vec![("general".into(), "text".into()), ("General".into(), "voice".into())]);
    assert_eq!(servers_of(&t, &tok).await, vec![srv]);
}

#[tokio::test]
async fn name_validated() {
    let t = setup().await;
    let (tok, _) = t.user("okabe").await;
    let (s, v) = t.call(Method::POST, "/servers", Some(&tok), Some(json!({"name": "   "}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let long = "я".repeat(51);
    let (s, _) = t.call(Method::POST, "/servers", Some(&tok), Some(json!({"name": long}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn member_cannot_rename_admin_can() {
    let t = setup().await;
    let (owner, _) = t.user("okabe").await;
    let (member, mid) = t.user("daru").await;
    let (admin, aid) = t.user("kurisu").await;
    let srv = t.create_server(&owner, "Лаб").await;
    t.add_member(srv.id, mid, 0).await;
    t.add_member(srv.id, aid, 2).await;
    let uri = format!("/servers/{}", srv.id);
    let (s, _) = t.call(Method::PATCH, &uri, Some(&member), Some(json!({"name": "Взлом"}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, v) = t.call(Method::PATCH, &uri, Some(&admin), Some(json!({"name": "Лаборатория"}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(serde_json::from_value::<Server>(v).unwrap().name, "Лаборатория");
}

#[tokio::test]
async fn non_member_gets_404() {
    let t = setup().await;
    let (owner, _) = t.user("okabe").await;
    let (stranger, _) = t.user("suzuha").await;
    let srv = t.create_server(&owner, "Лаб").await;
    for (m, uri) in [(Method::GET, format!("/servers/{}/members", srv.id)), (Method::PATCH, format!("/servers/{}", srv.id)), (Method::DELETE, format!("/servers/{}", srv.id))] {
        let (s, _) = t.call(m, &uri, Some(&stranger), Some(json!({"name": "x"}))).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{uri}");
    }
    assert!(servers_of(&t, &stranger).await.is_empty());
}

#[tokio::test]
async fn members_list() {
    let t = setup().await;
    let (owner, oid) = t.user("okabe").await;
    let (_, mid) = t.user("daru").await;
    let srv = t.create_server(&owner, "Лаб").await;
    let (_, aid) = t.user("kurisu").await;
    t.add_member(srv.id, mid, 0).await;
    t.add_member(srv.id, aid, 2).await;
    let (s, v) = t.call(Method::GET, &format!("/servers/{}/members", srv.id), Some(&owner), None).await;
    assert_eq!(s, StatusCode::OK);
    let mut ms: Vec<Member> = serde_json::from_value(v).unwrap();
    ms.sort_by_key(|m| m.user.id);
    assert_eq!(ms.iter().map(|m| (m.user.id, m.user.name.as_str())).collect::<Vec<_>>(), vec![(oid, "okabe"), (mid, "daru"), (aid, "kurisu")]);
    let (everyone, admin) = (role_id(&srv, 0), role_id(&srv, 2));
    let roles: Vec<(i64, Vec<i64>)> = ms.iter().map(|m| (m.role_id, m.role_ids.clone())).collect();
    assert_eq!(roles, vec![(admin, vec![]), (everyone, vec![]), (admin, vec![admin])], "владельцу на проводе — высшая роль");
}

#[tokio::test]
async fn owner_cannot_leave_member_can() {
    let t = setup().await;
    let (owner, _) = t.user("okabe").await;
    let (member, mid) = t.user("daru").await;
    let srv = t.create_server(&owner, "Лаб").await;
    t.add_member(srv.id, mid, 0).await;
    let uri = format!("/servers/{}/members/@me", srv.id);
    let (s, _) = t.call(Method::DELETE, &uri, Some(&owner), None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = t.call(Method::DELETE, &uri, Some(&member), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(servers_of(&t, &member).await.is_empty());
}

#[tokio::test]
async fn transfer_changes_only_owner() {
    let t = setup().await;
    let (owner, _) = t.user("okabe").await;
    let (heir, hid) = t.user("kurisu").await;
    let srv = t.create_server(&owner, "Лаб").await;
    t.add_member(srv.id, hid, 1).await;
    let (s, _) = t.call(Method::POST, &format!("/servers/{}/transfer", srv.id), Some(&heir), Some(json!({"user_id": hid}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "передать может только владелец");
    let (s, v) = t.call(Method::POST, &format!("/servers/{}/transfer", srv.id), Some(&owner), Some(json!({"user_id": hid}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let now = &servers_of(&t, &heir).await[0];
    assert_eq!(now.owner_id, hid);
    assert_eq!(now.my_role_ids, vec![role_id(&srv, 1)], "роли нового владельца не изменились");
    assert_eq!(now.my_role_id, role_id(&srv, 2), "владельцу на проводе — высшая роль сервера");
    let old = &servers_of(&t, &owner).await[0];
    assert_eq!((old.my_role_id, old.my_role_ids.clone()), (role_id(&srv, 0), vec![]), "прежнему владельцу ничего не добавилось");
    let uri = format!("/servers/{}", srv.id);
    assert_eq!(t.call(Method::DELETE, &uri, Some(&owner), None).await.0, StatusCode::FORBIDDEN, "прежний владелец — уже не владелец");
    assert_eq!(t.call(Method::DELETE, &uri, Some(&heir), None).await.0, StatusCode::NO_CONTENT);
}

/// Наследник, вышедший посреди передачи, владельцем не становится — в каком бы месте запроса он ни вышел.
#[tokio::test]
async fn departed_heir_never_becomes_owner() {
    let mut d = setup_on_disk().await;
    let (owner, oid) = d.t.user("okabe").await;
    let (_, hid) = d.t.user("kurisu").await;
    let srv = d.t.create_server(&owner, "Лаб").await;
    let uri = format!("/servers/{}/transfer", srv.id);
    // как обычный выход: владелец выйти не может
    let leave = "DELETE FROM server_members WHERE user_id = (SELECT id FROM users WHERE name = 'kurisu')
                 AND user_id NOT IN (SELECT owner_id FROM servers)";
    let mut refused = 0;
    for skip in 0..500 {
        sqlx::query("UPDATE servers SET owner_id = ?").bind(oid).execute(&d.t.pool).await.unwrap();
        sqlx::query("DELETE FROM server_members WHERE user_id = ?").bind(hid).execute(&d.t.pool).await.unwrap();
        d.t.add_member(srv.id, hid, 0).await;
        let ((code, v), _, waits) = d.call_with_writes_after(skip, Method::POST, &uri, &owner, json!({"user_id": hid}), leave).await;
        let now: (i64, i64) = sqlx::query_as("SELECT owner_id, (SELECT COUNT(*) FROM server_members WHERE user_id = ?) FROM servers")
            .bind(hid)
            .fetch_one(&d.t.pool)
            .await
            .unwrap();
        if code == StatusCode::OK {
            assert_eq!(now, (hid, 1), "без записи первые {skip} ожиданий: владелец — не участник");
        } else {
            assert_eq!((code, now), (StatusCode::NOT_FOUND, (oid, 0)), "без записи первые {skip} ожиданий: {v}");
            refused += 1;
        }
        if waits <= skip {
            assert!(refused > 0, "наследник ни разу не успел выйти");
            return d.close().await;
        }
    }
    panic!("запрос не заканчивается");
}

#[tokio::test]
async fn new_server_has_everyone_admin_moderator() {
    let t = setup().await;
    let (tok, _) = t.user("okabe").await;
    let srv = t.create_server(&tok, "Лаб").await;
    assert_eq!(srv.roles.iter().map(|r| r.position).collect::<Vec<_>>(), vec![2, 1, 0], "сверху вниз");
    let names: Vec<&str> = srv.roles.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["Админ", "Модератор", "@everyone"]);
    let everyone = &srv.roles[2];
    assert!(everyone.is_everyone);
    assert_eq!(everyone.permissions, perm::EVERYONE_DEFAULT);
    assert!(srv.roles[..2].iter().all(|r| !r.is_everyone && r.color.is_none() && !r.hoist));
    assert_eq!(srv.roles[0].permissions, perm::ALL & !perm::ADMINISTRATOR);
    assert_eq!(srv.roles[1].permissions, perm::KICK | perm::BAN | perm::DISCONNECT | perm::MANAGE_MESSAGES | perm::MENTION_EVERYONE);
}

#[tokio::test]
async fn owner_has_no_roles_but_all_perms() {
    let t = setup().await;
    let (tok, oid) = t.user("okabe").await;
    let srv = t.create_server(&tok, "Лаб").await;
    assert!(srv.my_role_ids.is_empty());
    assert_eq!(srv.my_role_id, role_id(&srv, 2), "на проводе — высшая роль сервера");
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM server_member_roles WHERE user_id = ?").bind(oid).fetch_one(&t.pool).await.unwrap();
    assert_eq!(n, 0);
    // всё, чего у @everyone нет: настройки сервера, каналы, баны
    let (s, v) = t.call(Method::PATCH, &format!("/servers/{}", srv.id), Some(&tok), Some(json!({"name": "Лаборатория"}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = t.call(Method::POST, &format!("/servers/{}/channels", srv.id), Some(&tok), Some(json!({"name": "новый", "kind": "text"}))).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(t.call(Method::GET, &format!("/servers/{}/bans", srv.id), Some(&tok), None).await.0, StatusCode::OK);
}

#[tokio::test]
async fn icon_upload_validates_and_replaces() {
    let t = setup().await;
    let (owner, _) = t.user("okabe").await;
    let srv = t.create_server(&owner, "Лаб").await;
    let uri = format!("/servers/{}/icon", srv.id);
    let (s, _, _, _) = t.call_raw(Method::PUT, &uri, Some(&owner), fake_png(256, 200)).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "не квадрат");
    let (s, _, _, _) = t.call_raw(Method::PUT, &uri, Some(&owner), fake_png(1024, 1024)).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "больше 512");
    let (s, v, _, _) = t.call_raw(Method::PUT, &uri, Some(&owner), fake_png(256, 256)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let k1 = serde_json::from_value::<Server>(v).unwrap().icon.unwrap();
    assert!(t.uploads.join(&k1).exists());
    let (s, v, _, _) = t.call_raw(Method::PUT, &uri, Some(&owner), fake_png(128, 128)).await;
    assert_eq!(s, StatusCode::OK);
    let k2 = serde_json::from_value::<Server>(v).unwrap().icon.unwrap();
    assert!(!t.uploads.join(&k1).exists(), "старая иконка удалена");
    let (s, _, _, body) = t.call_raw(Method::GET, &format!("/images/{k2}"), Some(&owner), vec![]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(&body[..4], b"\x89PNG");
}

#[tokio::test]
async fn delete_server_removes_files_and_voice() {
    let t = setup().await;
    let (owner, _) = t.user("okabe").await;
    let (admin, aid) = t.user("kurisu").await;
    let srv = t.create_server(&owner, "Лаб").await;
    t.add_member(srv.id, aid, 2).await;
    let (_, v, _, _) = t.call_raw(Method::PUT, &format!("/servers/{}/icon", srv.id), Some(&owner), fake_png(64, 64)).await;
    let key = serde_json::from_value::<Server>(v).unwrap().icon.unwrap();
    let voice: i64 = sqlx::query_scalar("SELECT id FROM channels WHERE server_id = ? AND kind = 'voice'")
        .bind(srv.id).fetch_one(&t.pool).await.unwrap();
    let room = format!("srv-{}-ch-{voice}", srv.id);
    t.set_voice(&room, &[aid]).await;
    let (s, _) = t.call(Method::DELETE, &format!("/servers/{}", srv.id), Some(&admin), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "удалить может только владелец");
    let (s, _) = t.call(Method::DELETE, &format!("/servers/{}", srv.id), Some(&owner), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(!t.uploads.join(&key).exists());
    eventually("выкинут", || t.removed() == vec![(room.clone(), aid.to_string())]).await;
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM channels WHERE server_id = ?").bind(srv.id).fetch_one(&t.pool).await.unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn server_limit_per_owner() {
    let t = setup().await;
    let (tok, _) = t.user("okabe").await;
    for i in 0..proto::limits::SERVERS_OWNED_MAX {
        t.create_server(&tok, &format!("s{i}")).await;
    }
    let (s, _) = t.call(Method::POST, "/servers", Some(&tok), Some(json!({"name": "лишний"}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

// ------------------------------------------------------------------ приглашения (задача 6)

async fn server_invite(t: &T, tok: &str, server: i64, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
    t.call(Method::POST, &format!("/servers/{server}/invites"), Some(tok), Some(body)).await
}

async fn new_invite(t: &T, tok: &str, server: i64, uses: u32) -> proto::Invite {
    let (s, v) = server_invite(t, tok, server, json!({"uses": uses})).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    serde_json::from_value(v).unwrap()
}

async fn invites_of(t: &T, tok: &str, server: i64) -> Vec<proto::Invite> {
    let (s, v) = t.call(Method::GET, &format!("/servers/{server}/invites"), Some(tok), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

#[tokio::test]
async fn register_by_server_invite_joins_that_server() {
    let t = setup().await;
    let (owner, _) = t.user("okabe").await;
    let srv = t.create_server(&owner, "Лаб").await;
    let inv = new_invite(&t, &owner, srv.id, 1).await;
    assert_eq!(inv.server_id, srv.id);
    let (s, v) = t.register(&inv.code, "mayuri").await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let tok = serde_json::from_value::<proto::AuthResponse>(v).unwrap().token;
    let list = servers_of(&t, &tok).await;
    assert_eq!(list.iter().map(|s| s.id).collect::<Vec<_>>(), vec![srv.id]);
    let mine = &list[0];
    assert_eq!(mine.roles.iter().find(|r| r.id == mine.my_role_id).unwrap().position, 0);
}

#[tokio::test]
async fn existing_user_joins_by_code() {
    let t = setup().await;
    let (owner, _) = t.user("okabe").await;
    let (guest, _) = t.user("suzuha").await;
    let srv = t.create_server(&owner, "Лаб").await;
    let inv = new_invite(&t, &owner, srv.id, 2).await;
    let (s, v) = t.call(Method::POST, &format!("/invites/{}/join", inv.code.to_lowercase()), Some(&guest), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(serde_json::from_value::<Server>(v).unwrap().id, srv.id);
    assert_eq!(servers_of(&t, &guest).await.len(), 1);
    // второй раз — без списания
    let (s, _) = t.call(Method::POST, &format!("/invites/{}/join", inv.code), Some(&guest), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(invites_of(&t, &owner, srv.id).await[0].uses_left, 1);
    let (s, v) = t.call(Method::POST, "/invites/NOPE-NOPE-NOPE/join", Some(&guest), None).await;
    assert_eq!((s, err(&v)), (StatusCode::BAD_REQUEST, "invalid_invite".to_string()));
}

/// Бан, записанный посреди вступления, его останавливает — в каком бы месте запроса он ни случился.
#[tokio::test]
async fn ban_while_joining_blocks_it() {
    let mut d = setup_on_disk().await;
    let (owner, _) = d.t.user("okabe").await;
    let (guest, _) = d.t.user("suzuha").await;
    let srv = d.t.create_server(&owner, "Лаб").await;
    let uri = format!("/invites/{}/join", new_invite(&d.t, &owner, srv.id, 1).await.code);
    let ban = "INSERT OR IGNORE INTO server_bans (server_id, user_id, by_user, created_at)
               SELECT s.id, u.id, s.owner_id, 0 FROM servers s JOIN users u ON u.name = 'suzuha'
               WHERE NOT EXISTS (SELECT 1 FROM server_members m WHERE m.server_id = s.id AND m.user_id = u.id)";
    let mut refused = 0;
    for skip in 0..500 {
        for reset in [
            "DELETE FROM server_bans",
            "DELETE FROM server_members WHERE user_id <> (SELECT owner_id FROM servers)",
            "UPDATE invites SET uses_left = 1",
        ] {
            sqlx::query(reset).execute(&d.t.pool).await.unwrap();
        }
        let ((code, v), _, waits) = d.call_with_writes_after(skip, Method::POST, &uri, &guest, json!({}), ban).await;
        let now: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM server_bans), (SELECT COUNT(*) FROM server_members) - 1, (SELECT uses_left FROM invites)",
        )
        .fetch_one(&d.t.pool)
        .await
        .unwrap();
        if code == StatusCode::OK {
            assert_eq!(now, (0, 1, 0), "без записи первые {skip} ожиданий: забаненный вступил");
        } else {
            assert_eq!((code, err(&v), now), (StatusCode::FORBIDDEN, "banned".to_string(), (1, 0, 1)), "без записи первые {skip} ожиданий");
            refused += 1;
        }
        if waits <= skip {
            assert!(refused > 0, "бан ни разу не успел");
            return d.close().await;
        }
    }
    panic!("запрос не заканчивается");
}

#[tokio::test]
async fn banned_cannot_join_by_new_invite() {
    let t = setup().await;
    let (owner, oid) = t.user("okabe").await;
    let (guest, gid) = t.user("suzuha").await;
    let srv = t.create_server(&owner, "Лаб").await;
    sqlx::query("INSERT INTO server_bans (server_id, user_id, by_user, created_at) VALUES (?, ?, ?, 0)")
        .bind(srv.id).bind(gid).bind(oid).execute(&t.pool).await.unwrap();
    let inv = new_invite(&t, &owner, srv.id, 5).await;
    let (s, v) = t.call(Method::POST, &format!("/invites/{}/join", inv.code), Some(&guest), None).await;
    assert_eq!((s, err(&v)), (StatusCode::FORBIDDEN, "banned".to_string()));
    assert_eq!(invites_of(&t, &owner, srv.id).await[0].uses_left, 5, "попытка не списала использование");
}

#[tokio::test]
async fn any_member_can_invite_and_sees_own() {
    let t = setup().await;
    let (owner, _) = t.user("okabe").await;
    let (member, mid) = t.user("daru").await;
    let (stranger, _) = t.user("suzuha").await;
    let srv = t.create_server(&owner, "Лаб").await;
    t.add_member(srv.id, mid, 0).await;
    let mine = new_invite(&t, &member, srv.id, 1).await;
    let owners = new_invite(&t, &owner, srv.id, 1).await;
    assert_eq!(invites_of(&t, &member, srv.id).await, vec![mine.clone()]);
    assert_eq!(invites_of(&t, &owner, srv.id).await.len(), 2);
    let (s, _) = server_invite(&t, &stranger, srv.id, json!({})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // отозвать: своё — да, чужое — нет, владелец — любое
    let (s, _) = t.call(Method::DELETE, &format!("/invites/{}", owners.code), Some(&member), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = t.call(Method::DELETE, &format!("/invites/{}", mine.code), Some(&member), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = t.call(Method::DELETE, &format!("/invites/{}", owners.code), Some(&owner), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(invites_of(&t, &owner, srv.id).await.iter().all(|i| i.revoked));
}

#[tokio::test]
async fn invite_preview_public() {
    let t = setup().await;
    let (owner, _) = t.user("okabe").await;
    let srv = t.create_server(&owner, "Лаборатория").await;
    let inv = new_invite(&t, &owner, srv.id, 1).await;
    let (s, v) = t.call(Method::GET, &format!("/invites/{}", inv.code), None, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(serde_json::from_value::<proto::InvitePreview>(v).unwrap().server_name, "Лаборатория");
    let (s, _) = t.call(Method::GET, "/invites/NOPE-NOPE-NOPE", None, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn legacy_post_invites_targets_server_1() {
    let t = setup().await;
    let admin = t.admin().await;
    let inv = t.invite(&admin, json!({})).await;
    assert_eq!(inv.server_id, 1);
    let (s, v) = t.register(&inv.code, "mayuri").await;
    assert_eq!(s, StatusCode::CREATED);
    let tok = serde_json::from_value::<proto::AuthResponse>(v).unwrap().token;
    assert_eq!(servers_of(&t, &tok).await[0].id, 1);
}

// ------------------------------------------------------------------ роли и модерация (задача 7)

fn role_id(srv: &Server, position: i32) -> i64 {
    srv.roles.iter().find(|r| r.position == position).unwrap().id
}

async fn set_role_old(t: &T, tok: &str, srv: &Server, uid: i64, position: i32) -> (StatusCode, serde_json::Value) {
    t.call(Method::PUT, &format!("/servers/{}/members/{uid}/role", srv.id), Some(tok), Some(json!({"role_id": role_id(srv, position)}))).await
}

/// Сервер с владельцем, админом, модератором и участником.
async fn crew(t: &T) -> (Server, [(String, i64); 4]) {
    let o = t.user("okabe").await;
    let a = t.user("kurisu").await;
    let m = t.user("daru").await;
    let u = t.user("mayuri").await;
    let srv = t.create_server(&o.0, "Лаб").await;
    t.add_member(srv.id, a.1, 2).await;
    t.add_member(srv.id, m.1, 1).await;
    t.add_member(srv.id, u.1, 0).await;
    (srv, [o, a, m, u])
}

#[tokio::test]
async fn old_set_role_returns_409() {
    let t = setup().await;
    let (srv, [o, a, m, u]) = crew(&t).await;
    for (tok, uid) in [(&o.0, u.1), (&a.0, u.1), (&u.0, m.1)] {
        let (s, v) = set_role_old(&t, tok, &srv, uid, 1).await;
        assert_eq!((s, err(&v)), (StatusCode::CONFLICT, "update_required".to_string()), "{v}");
        assert_eq!(v["message"], "Обновите Murmur");
    }
    let (stranger, _) = t.user("suzuha").await;
    assert_eq!(set_role_old(&t, &stranger, &srv, u.1, 1).await.0, StatusCode::NOT_FOUND, "не участник — как раньше");
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM server_member_roles WHERE user_id = ?").bind(u.1).fetch_one(&t.pool).await.unwrap();
    assert_eq!(n, 0, "роли не тронуты");
}

#[tokio::test]
async fn kick_removes_member_roles() {
    let t = setup().await;
    let (srv, [o, _, m, _]) = crew(&t).await;
    let count = || sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM server_member_roles WHERE server_id = ? AND user_id = ?").bind(srv.id).bind(m.1);
    assert_eq!(count().fetch_one(&t.pool).await.unwrap(), 1);
    assert_eq!(t.call(Method::DELETE, &format!("/servers/{}/members/{}", srv.id, m.1), Some(&o.0), None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(count().fetch_one(&t.pool).await.unwrap(), 0);
}

#[tokio::test]
async fn moderator_kicks_member_not_admin() {
    let t = setup().await;
    let (srv, [_, a, m, u]) = crew(&t).await;
    let kick = |uid: i64| format!("/servers/{}/members/{uid}", srv.id);
    assert_eq!(t.call(Method::DELETE, &kick(a.1), Some(&m.0), None).await.0, StatusCode::FORBIDDEN);
    assert_eq!(t.call(Method::DELETE, &kick(m.1), Some(&u.0), None).await.0, StatusCode::FORBIDDEN);
    assert_eq!(t.call(Method::DELETE, &kick(u.1), Some(&m.0), None).await.0, StatusCode::NO_CONTENT);
    assert!(servers_of(&t, &u.0).await.is_empty());
    // кикнутый может вернуться по приглашению
    let inv = new_invite(&t, &m.0, srv.id, 1).await;
    assert_eq!(t.call(Method::POST, &format!("/invites/{}/join", inv.code), Some(&u.0), None).await.0, StatusCode::OK);
}

/// Комната голосового канала, созданного вместе с сервером (из несуществующих каналов сверка выкидывает).
async fn voice_room(t: &T, server: i64) -> String {
    let ch: i64 = sqlx::query_scalar("SELECT id FROM channels WHERE server_id = ? AND kind = 'voice'").bind(server).fetch_one(&t.pool).await.unwrap();
    format!("srv-{server}-ch-{ch}")
}

#[tokio::test]
async fn kick_removes_from_voice() {
    let t = setup().await;
    let (srv, [o, _, _, u]) = crew(&t).await;
    let room = voice_room(&t, srv.id).await;
    t.set_voice(&room, &[u.1, o.1]).await;
    assert_eq!(t.call(Method::DELETE, &format!("/servers/{}/members/{}", srv.id, u.1), Some(&o.0), None).await.0, StatusCode::NO_CONTENT);
    eventually("выкинут", || t.removed() == vec![(room.clone(), u.1.to_string())]).await;
}

/// LiveKit недоступен — человек всё равно уходит с сервера (из комнаты его потом уберёт сверка).
#[tokio::test]
async fn leaving_does_not_need_livekit() {
    let t = setup().await;
    let (srv, [o, a, m, u]) = crew(&t).await;
    let room = voice_room(&t, srv.id).await;
    t.set_voice(&room, &[a.1, m.1, u.1]).await;
    t.rooms.fail_remove.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
    let members = format!("/servers/{}/members", srv.id);
    assert_eq!(t.call(Method::DELETE, &format!("{members}/@me"), Some(&a.0), None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(t.call(Method::DELETE, &format!("{members}/{}", m.1), Some(&o.0), None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(t.call(Method::POST, &format!("/servers/{}/bans", srv.id), Some(&o.0), Some(json!({"user_id": u.1}))).await.0, StatusCode::NO_CONTENT);
    for who in [&a, &m, &u] {
        assert!(servers_of(&t, &who.0).await.is_empty());
    }
    t.rooms.fail_remove.store(0, std::sync::atomic::Ordering::SeqCst);
    backend::voice::reconcile(&t.state).await.unwrap();
    let removed = t.removed();
    assert!([a.1, m.1, u.1].iter().all(|id| removed.contains(&(room.clone(), id.to_string()))), "{removed:?}");
}

#[tokio::test]
async fn disconnect_only_from_voice() {
    let t = setup().await;
    let (srv, [_, a, m, u]) = crew(&t).await;
    let room = voice_room(&t, srv.id).await;
    t.set_voice(&room, &[u.1, a.1]).await;
    let dc = |uid: i64| format!("/servers/{}/members/{uid}/disconnect", srv.id);
    assert_eq!(t.call(Method::POST, &dc(a.1), Some(&m.0), None).await.0, StatusCode::FORBIDDEN);
    assert_eq!(t.call(Method::POST, &dc(u.1), Some(&m.0), None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(t.removed(), vec![(room, u.1.to_string())]);
    assert_eq!(servers_of(&t, &u.0).await.len(), 1, "остался на сервере");
}

#[tokio::test]
async fn ban_removes_and_blocks_rejoin() {
    let t = setup().await;
    let (srv, [o, _, m, u]) = crew(&t).await;
    let room = voice_room(&t, srv.id).await;
    t.set_voice(&room, &[u.1]).await;
    let bans = format!("/servers/{}/bans", srv.id);
    let (s, _) = t.call(Method::POST, &bans, Some(&m.0), Some(json!({"user_id": u.1, "reason": "спам"}))).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(servers_of(&t, &u.0).await.is_empty());
    eventually("выкинут", || t.removed() == vec![(room.clone(), u.1.to_string())]).await;
    let (s, v) = t.call(Method::GET, &bans, Some(&m.0), None).await;
    assert_eq!(s, StatusCode::OK);
    let list: Vec<proto::Ban> = serde_json::from_value(v).unwrap();
    assert_eq!((list[0].user.id, list[0].reason.as_deref()), (u.1, Some("спам")));
    let inv = new_invite(&t, &o.0, srv.id, 1).await;
    let (s, v) = t.call(Method::POST, &format!("/invites/{}/join", inv.code), Some(&u.0), None).await;
    assert_eq!((s, err(&v)), (StatusCode::FORBIDDEN, "banned".to_string()));
    // разбан — можно вернуться
    assert_eq!(t.call(Method::DELETE, &format!("{bans}/{}", u.1), Some(&m.0), None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(t.call(Method::POST, &format!("/invites/{}/join", inv.code), Some(&u.0), None).await.0, StatusCode::OK);
}

#[tokio::test]
async fn member_cannot_ban() {
    let t = setup().await;
    let (srv, [_, _, m, u]) = crew(&t).await;
    let (s, _) = t.call(Method::POST, &format!("/servers/{}/bans", srv.id), Some(&u.0), Some(json!({"user_id": m.1}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

/// Старый клиент (≤0.4.9) считает права по одной роли: владельцу на проводе отдаём высшую роль сервера
/// (в БД у него по-прежнему @everyone), а без других ролей — @everyone.
#[tokio::test]
async fn owner_wire_role_is_highest() {
    let t = setup().await;
    let (tok, oid) = t.user("okabe").await;
    let (_, mid) = t.user("mayuri").await;
    let srv = t.create_server(&tok, "Лаб").await;
    t.add_member(srv.id, mid, 1).await;
    let mine = &servers_of(&t, &tok).await[0];
    assert_eq!(mine.my_role_id, role_id(&srv, 2));
    assert!(mine.my_role_ids.is_empty());
    let (s, v) = t.call(Method::GET, &format!("/servers/{}/members", srv.id), Some(&tok), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let ms: Vec<Member> = serde_json::from_value(v).unwrap();
    let me = ms.iter().find(|m| m.user.id == oid).unwrap();
    assert_eq!((me.role_id, me.role_ids.clone()), (role_id(&srv, 2), vec![]));
    assert_eq!(ms.iter().find(|m| m.user.id == mid).unwrap().role_id, role_id(&srv, 1), "остальным — их высшая");
    let db: i64 = sqlx::query_scalar("SELECT role_id FROM server_members WHERE server_id = ? AND user_id = ?")
        .bind(srv.id)
        .bind(oid)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(db, role_id(&srv, 0), "в БД у владельца — @everyone");
    for pos in [2, 1] {
        let (s, v) = t.call(Method::DELETE, &format!("/servers/{}/roles/{}", srv.id, role_id(&srv, pos)), Some(&tok), None).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{v}");
    }
    assert_eq!(servers_of(&t, &tok).await[0].my_role_id, role_id(&srv, 0), "других ролей нет — @everyone");
}


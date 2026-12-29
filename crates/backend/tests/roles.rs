//! Роли этапа 1: API ролей, иерархия, выдача нескольких ролей, рассылка изменений.

mod common;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use common::*;
use proto::{Member, Role, Server, ServerEvent, perm};
use serde_json::{Value, json};
use tower::ServiceExt;

struct Stream {
    body: Body,
    buf: String,
}

impl Stream {
    async fn open(t: &T, tok: &str) -> Stream {
        let req = Request::builder().uri("/events").header(header::AUTHORIZATION, format!("Bearer {tok}")).body(Body::empty()).unwrap();
        let resp = t.app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut s = Stream { body: resp.into_body(), buf: String::new() };
        assert_eq!(s.next().await, ServerEvent::Hello);
        s
    }
    async fn next(&mut self) -> ServerEvent {
        next_event(&mut self.body, &mut self.buf).await
    }
}

/// Сервер с владельцем, админом (позиция 2), модератором (1) и участником (только @everyone).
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

async fn roles(t: &T, tok: &str, sid: i64) -> Vec<Role> {
    let (s, v) = t.call(Method::GET, &format!("/servers/{sid}/roles"), Some(tok), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

fn by_name<'a>(rs: &'a [Role], name: &str) -> &'a Role {
    rs.iter().find(|r| r.name == name).unwrap_or_else(|| panic!("нет роли {name}"))
}

/// (имя, позиция) сверху вниз.
fn layout(rs: &[Role]) -> Vec<(String, i32)> {
    rs.iter().map(|r| (r.name.clone(), r.position)).collect()
}

async fn create(t: &T, tok: &str, sid: i64, name: &str) -> (StatusCode, Value) {
    t.call(Method::POST, &format!("/servers/{sid}/roles"), Some(tok), Some(json!({"name": name}))).await
}

async fn create_ok(t: &T, tok: &str, sid: i64, name: &str) -> Role {
    let (s, v) = create(t, tok, sid, name).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    serde_json::from_value(v).unwrap()
}

async fn patch(t: &T, tok: &str, sid: i64, rid: i64, body: Value) -> (StatusCode, Value) {
    t.call(Method::PATCH, &format!("/servers/{sid}/roles/{rid}"), Some(tok), Some(body)).await
}

async fn del(t: &T, tok: &str, sid: i64, rid: i64) -> StatusCode {
    t.call(Method::DELETE, &format!("/servers/{sid}/roles/{rid}"), Some(tok), None).await.0
}

async fn order(t: &T, tok: &str, sid: i64, ids: &[i64]) -> (StatusCode, Value) {
    t.call(Method::PUT, &format!("/servers/{sid}/roles/order"), Some(tok), Some(json!({"role_ids": ids}))).await
}

async fn set_roles(t: &T, tok: &str, sid: i64, uid: i64, ids: &[i64]) -> (StatusCode, Value) {
    t.call(Method::PUT, &format!("/servers/{sid}/members/{uid}/roles"), Some(tok), Some(json!({"role_ids": ids}))).await
}

async fn members(t: &T, tok: &str, sid: i64) -> Vec<Member> {
    let (s, v) = t.call(Method::GET, &format!("/servers/{sid}/members"), Some(tok), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

fn member_of(ms: &[Member], uid: i64) -> &Member {
    ms.iter().find(|m| m.user.id == uid).unwrap()
}

async fn db_role_id(t: &T, sid: i64, uid: i64) -> i64 {
    sqlx::query_scalar("SELECT role_id FROM server_members WHERE server_id = ? AND user_id = ?")
        .bind(sid)
        .bind(uid)
        .fetch_one(&t.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn list_for_any_member_only() {
    let t = setup().await;
    let (srv, [_, _, _, u]) = crew(&t).await;
    let rs = roles(&t, &u.0, srv.id).await;
    assert_eq!(layout(&rs), vec![("Админ".into(), 2), ("Модератор".into(), 1), ("@everyone".into(), 0)]);
    let stranger = t.user("faris").await;
    assert_eq!(t.call(Method::GET, &format!("/servers/{}/roles", srv.id), Some(&stranger.0), None).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn create_role_goes_above_everyone() {
    let t = setup().await;
    let (srv, [o, ..]) = crew(&t).await;
    let r = create_ok(&t, &o.0, srv.id, "  Новая  ").await;
    assert_eq!((r.name.as_str(), r.position, r.permissions, r.color, r.hoist, r.is_everyone), ("Новая", 1, 0, None, false, false));
    let rs = roles(&t, &o.0, srv.id).await;
    assert_eq!(
        layout(&rs),
        vec![("Админ".into(), 3), ("Модератор".into(), 2), ("Новая".into(), 1), ("@everyone".into(), 0)]
    );
}

#[tokio::test]
async fn admin_with_manage_roles_can_create() {
    let t = setup().await;
    let (srv, [_, a, ..]) = crew(&t).await;
    assert_eq!(create_ok(&t, &a.0, srv.id, "От админа").await.position, 1);
}

#[tokio::test]
async fn roles_limit() {
    let t = setup().await;
    let (srv, [o, ..]) = crew(&t).await;
    for i in 2..proto::limits::ROLES_MAX {
        create_ok(&t, &o.0, srv.id, &format!("r{i}")).await;
    }
    assert_eq!(create(&t, &o.0, srv.id, "лишняя").await.0, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn member_without_manage_roles_gets_403() {
    let t = setup().await;
    let (srv, [_, _, m, u]) = crew(&t).await;
    let rs = roles(&t, &u.0, srv.id).await;
    let everyone = by_name(&rs, "@everyone").id;
    for tok in [&m.0, &u.0] {
        assert_eq!(create(&t, tok, srv.id, "x").await.0, StatusCode::FORBIDDEN);
        assert_eq!(patch(&t, tok, srv.id, everyone, json!({"permissions": 0})).await.0, StatusCode::FORBIDDEN);
        assert_eq!(set_roles(&t, tok, srv.id, u.1, &[]).await.0, StatusCode::FORBIDDEN);
    }
    assert_eq!(del(&t, &m.0, srv.id, everyone).await, StatusCode::FORBIDDEN);
}

/// Владелец даёт модератору MANAGE_ROLES (и KICK — остальное как было).
async fn moderator_manages_roles(t: &T, owner: &str, sid: i64) -> Vec<Role> {
    let rs = roles(t, owner, sid).await;
    let mid = by_name(&rs, "Модератор").id;
    let (s, v) = patch(t, owner, sid, mid, json!({"permissions": perm::MANAGE_ROLES | perm::KICK})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    roles(t, owner, sid).await
}

#[tokio::test]
async fn cannot_edit_role_at_or_above_me() {
    let t = setup().await;
    let (srv, [o, _, m, _]) = crew(&t).await;
    let rs = moderator_manages_roles(&t, &o.0, srv.id).await;
    assert_eq!(patch(&t, &m.0, srv.id, by_name(&rs, "Админ").id, json!({"name": "Пусто"})).await.0, StatusCode::FORBIDDEN);
    assert_eq!(patch(&t, &m.0, srv.id, by_name(&rs, "Модератор").id, json!({"name": "Бог"})).await.0, StatusCode::FORBIDDEN, "свою — тоже нельзя");
    assert_eq!(del(&t, &m.0, srv.id, by_name(&rs, "Админ").id).await, StatusCode::FORBIDDEN);
    assert_eq!(del(&t, &m.0, srv.id, by_name(&rs, "Модератор").id).await, StatusCode::FORBIDDEN);
    let rs = roles(&t, &o.0, srv.id).await;
    assert_eq!(layout(&rs), vec![("Админ".into(), 2), ("Модератор".into(), 1), ("@everyone".into(), 0)], "ничего не поменялось");
}

#[tokio::test]
async fn cannot_grant_bit_i_dont_have() {
    let t = setup().await;
    let (srv, [o, _, m, _]) = crew(&t).await;
    moderator_manages_roles(&t, &o.0, srv.id).await;
    let low = create_ok(&t, &o.0, srv.id, "Нижняя").await;
    assert_eq!(patch(&t, &m.0, srv.id, low.id, json!({"permissions": perm::MANAGE_SERVER})).await.0, StatusCode::FORBIDDEN);
    let (s, v) = patch(&t, &m.0, srv.id, low.id, json!({"permissions": perm::KICK, "name": "Кикеры", "color": 0x00FF00, "hoist": true})).await;
    assert_eq!(s, StatusCode::OK, "свой бит — можно: {v}");
    let r: Role = serde_json::from_value(v).unwrap();
    assert_eq!((r.permissions, r.name.as_str(), r.color, r.hoist), (perm::KICK, "Кикеры", Some(0x00FF00), true));
    let (s, v) = patch(&t, &o.0, srv.id, low.id, json!({"permissions": perm::MANAGE_SERVER})).await;
    assert_eq!(s, StatusCode::OK, "владельцу — можно: {v}");
    assert_eq!(serde_json::from_value::<Role>(v).unwrap().permissions, perm::MANAGE_SERVER);
}

#[tokio::test]
async fn unknown_bits_rejected() {
    let t = setup().await;
    let (srv, [o, ..]) = crew(&t).await;
    let r = create_ok(&t, &o.0, srv.id, "x").await;
    // 1 << 18 — теперь право MENTION_EVERYONE; за пределами ALL битов нет
    assert_eq!(patch(&t, &o.0, srv.id, r.id, json!({"permissions": 1u32 << 19})).await.0, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn everyone_only_perms_editable() {
    let t = setup().await;
    let (srv, [o, ..]) = crew(&t).await;
    let everyone = by_name(&roles(&t, &o.0, srv.id).await, "@everyone").id;
    assert_eq!(patch(&t, &o.0, srv.id, everyone, json!({"name": "все"})).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(patch(&t, &o.0, srv.id, everyone, json!({"color": 0xFF0000})).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(patch(&t, &o.0, srv.id, everyone, json!({"hoist": true})).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, v) = patch(&t, &o.0, srv.id, everyone, json!({"permissions": perm::SEND_MESSAGES})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let r: Role = serde_json::from_value(v).unwrap();
    assert_eq!((r.name.as_str(), r.permissions, r.is_everyone), ("@everyone", perm::SEND_MESSAGES, true));
}

#[tokio::test]
async fn cannot_delete_everyone() {
    let t = setup().await;
    let (srv, [o, ..]) = crew(&t).await;
    let everyone = by_name(&roles(&t, &o.0, srv.id).await, "@everyone").id;
    assert_eq!(del(&t, &o.0, srv.id, everyone).await, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn foreign_role_is_404() {
    let t = setup().await;
    let (srv, [o, ..]) = crew(&t).await;
    let other = t.create_server(&o.0, "Другой").await;
    let foreign = other.roles[0].id;
    assert_eq!(patch(&t, &o.0, srv.id, foreign, json!({"name": "x"})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(del(&t, &o.0, srv.id, foreign).await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn delete_role_keeps_members() {
    let t = setup().await;
    let (srv, [o, a, m, u]) = crew(&t).await;
    let rs = roles(&t, &o.0, srv.id).await;
    let (admin, moder, everyone) = (by_name(&rs, "Админ").id, by_name(&rs, "Модератор").id, by_name(&rs, "@everyone").id);
    let (s, v) = set_roles(&t, &o.0, srv.id, u.1, &[admin, moder]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(del(&t, &o.0, srv.id, admin).await, StatusCode::NO_CONTENT);
    let ms = members(&t, &o.0, srv.id).await;
    assert_eq!(ms.len(), 4, "все остались на сервере");
    assert_eq!((member_of(&ms, u.1).role_id, member_of(&ms, u.1).role_ids.clone()), (moder, vec![moder]), "следующая роль");
    assert_eq!((member_of(&ms, a.1).role_id, member_of(&ms, a.1).role_ids.clone()), (everyone, vec![]), "только @everyone");
    assert_eq!(member_of(&ms, m.1).role_id, moder);
    assert_eq!(db_role_id(&t, srv.id, u.1).await, moder);
    assert_eq!(db_role_id(&t, srv.id, a.1).await, everyone);
    let rs = roles(&t, &o.0, srv.id).await;
    assert_eq!(layout(&rs), vec![("Модератор".into(), 1), ("@everyone".into(), 0)], "позиции сдвинулись");
}

#[tokio::test]
async fn delete_middle_role_shifts_upper() {
    let t = setup().await;
    let (srv, [o, ..]) = crew(&t).await;
    let moder = by_name(&roles(&t, &o.0, srv.id).await, "Модератор").id;
    create_ok(&t, &o.0, srv.id, "Нижняя").await;
    assert_eq!(del(&t, &o.0, srv.id, moder).await, StatusCode::NO_CONTENT);
    let rs = roles(&t, &o.0, srv.id).await;
    assert_eq!(layout(&rs), vec![("Админ".into(), 2), ("Нижняя".into(), 1), ("@everyone".into(), 0)]);
}

#[tokio::test]
async fn order_cannot_touch_roles_at_or_above_me() {
    let t = setup().await;
    let (srv, [o, a, ..]) = crew(&t).await;
    create_ok(&t, &o.0, srv.id, "Нижняя").await;
    let rs = roles(&t, &o.0, srv.id).await;
    let (admin, moder, low) = (by_name(&rs, "Админ").id, by_name(&rs, "Модератор").id, by_name(&rs, "Нижняя").id);
    assert_eq!(order(&t, &a.0, srv.id, &[moder, admin, low]).await.0, StatusCode::FORBIDDEN, "свою роль двигать нельзя");
    assert_eq!(order(&t, &a.0, srv.id, &[low, moder, admin]).await.0, StatusCode::FORBIDDEN);
    assert_eq!(layout(&roles(&t, &o.0, srv.id).await), layout(&rs), "ничего не поменялось");
}

#[tokio::test]
async fn order_reorders_lower_roles() {
    let t = setup().await;
    let (srv, [o, a, ..]) = crew(&t).await;
    create_ok(&t, &o.0, srv.id, "Нижняя").await;
    let rs = roles(&t, &o.0, srv.id).await;
    let (admin, moder, low) = (by_name(&rs, "Админ").id, by_name(&rs, "Модератор").id, by_name(&rs, "Нижняя").id);
    let (s, v) = order(&t, &a.0, srv.id, &[admin, low, moder]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let back: Vec<Role> = serde_json::from_value(v).unwrap();
    let want = vec![("Админ".into(), 3), ("Нижняя".into(), 2), ("Модератор".into(), 1), ("@everyone".into(), 0)];
    assert_eq!(layout(&back), want);
    assert_eq!(layout(&roles(&t, &o.0, srv.id).await), want);
    // владелец двигает что угодно
    let (s, v) = order(&t, &o.0, srv.id, &[moder, low, admin]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        layout(&roles(&t, &o.0, srv.id).await),
        vec![("Модератор".into(), 3), ("Нижняя".into(), 2), ("Админ".into(), 1), ("@everyone".into(), 0)]
    );
}

#[tokio::test]
async fn order_requires_full_list() {
    let t = setup().await;
    let (srv, [o, ..]) = crew(&t).await;
    let rs = roles(&t, &o.0, srv.id).await;
    let (admin, moder, everyone) = (by_name(&rs, "Админ").id, by_name(&rs, "Модератор").id, by_name(&rs, "@everyone").id);
    let other = t.create_server(&o.0, "Другой").await;
    for ids in [vec![admin], vec![admin, moder, everyone], vec![admin, admin], vec![admin, moder, moder], vec![admin, other.roles[0].id]] {
        assert_eq!(order(&t, &o.0, srv.id, &ids).await.0, StatusCode::BAD_REQUEST, "{ids:?}");
    }
}

/// Порядок меняет высшую роль человека: GET members, событие MemberUpserted и server_members.role_id согласны.
#[tokio::test]
async fn order_changes_top_role() {
    let t = setup().await;
    let (srv, [o, _, _, u]) = crew(&t).await;
    let rs = roles(&t, &o.0, srv.id).await;
    let (admin, moder) = (by_name(&rs, "Админ").id, by_name(&rs, "Модератор").id);
    set_roles(&t, &o.0, srv.id, u.1, &[admin, moder]).await;
    assert_eq!(db_role_id(&t, srv.id, u.1).await, admin);
    let mut s = Stream::open(&t, &o.0).await;
    let (st, v) = order(&t, &o.0, srv.id, &[moder, admin]).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let mut upserted = None;
    for _ in 0..8 {
        if let ServerEvent::MemberUpserted { server_id, member } = s.next().await
            && server_id == srv.id
            && member.user.id == u.1
        {
            upserted = Some(member);
            break;
        }
    }
    let upserted = upserted.expect("MemberUpserted для mayuri");
    assert_eq!((upserted.role_id, upserted.role_ids.clone()), (moder, vec![moder, admin]));
    let listed = members(&t, &o.0, srv.id).await;
    let listed = member_of(&listed, u.1);
    assert_eq!((listed.role_id, listed.role_ids.clone()), (moder, vec![moder, admin]));
    assert_eq!(db_role_id(&t, srv.id, u.1).await, moder);
}

#[tokio::test]
async fn set_member_roles_multiple() {
    let t = setup().await;
    let (srv, [o, _, _, u]) = crew(&t).await;
    let v = t.user("ruka").await;
    t.add_member(srv.id, v.1, 0).await;
    let kick = create_ok(&t, &o.0, srv.id, "Кик").await;
    patch(&t, &o.0, srv.id, kick.id, json!({"permissions": perm::KICK})).await;
    let manage = create_ok(&t, &o.0, srv.id, "Сервер").await; // новая встаёт под «Кик»
    patch(&t, &o.0, srv.id, manage.id, json!({"permissions": perm::MANAGE_SERVER})).await;
    let (s, body) = set_roles(&t, &o.0, srv.id, u.1, &[kick.id, manage.id, kick.id]).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let m: Member = serde_json::from_value(body).unwrap();
    assert_eq!((m.role_id, m.role_ids.clone()), (kick.id, vec![kick.id, manage.id]), "role_id — высшая");
    // права — OR всех ролей: может и переименовать сервер, и кикнуть
    let (s, b) = t.call(Method::PATCH, &format!("/servers/{}", srv.id), Some(&u.0), Some(json!({"name": "Новое"}))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(t.call(Method::DELETE, &format!("/servers/{}/members/{}", srv.id, v.1), Some(&u.0), None).await.0, StatusCode::NO_CONTENT);
    // снять все роли
    let (s, body) = set_roles(&t, &o.0, srv.id, u.1, &[]).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let m: Member = serde_json::from_value(body).unwrap();
    assert!(m.role_ids.is_empty());
    assert_eq!(m.role_id, by_name(&roles(&t, &o.0, srv.id).await, "@everyone").id);
}

#[tokio::test]
async fn set_member_roles_rejects_bad_ids() {
    let t = setup().await;
    let (srv, [o, _, _, u]) = crew(&t).await;
    let everyone = by_name(&roles(&t, &o.0, srv.id).await, "@everyone").id;
    let other = t.create_server(&o.0, "Другой").await;
    for ids in [vec![everyone], vec![other.roles[0].id], vec![999_999]] {
        assert_eq!(set_roles(&t, &o.0, srv.id, u.1, &ids).await.0, StatusCode::BAD_REQUEST, "{ids:?}");
    }
    let stranger = t.user("faris").await;
    assert_eq!(set_roles(&t, &o.0, srv.id, stranger.1, &[]).await.0, StatusCode::NOT_FOUND, "не участник");
}

#[tokio::test]
async fn cannot_assign_role_at_or_above_me() {
    let t = setup().await;
    let (srv, [o, a, m, u]) = crew(&t).await;
    let rs = roles(&t, &o.0, srv.id).await;
    let (admin, moder) = (by_name(&rs, "Админ").id, by_name(&rs, "Модератор").id);
    assert_eq!(set_roles(&t, &a.0, srv.id, u.1, &[admin]).await.0, StatusCode::FORBIDDEN, "свою роль выдать нельзя");
    assert_eq!(set_roles(&t, &a.0, srv.id, o.1, &[moder]).await.0, StatusCode::FORBIDDEN, "владельцу — нельзя");
    let a2 = t.user("moeka").await;
    t.add_member(srv.id, a2.1, 2).await;
    assert_eq!(set_roles(&t, &a.0, srv.id, a2.1, &[admin, moder]).await.0, StatusCode::FORBIDDEN, "равному — нельзя");
    assert_eq!(set_roles(&t, &a.0, srv.id, m.1, &[]).await.0, StatusCode::OK, "нижнему — можно снять роль ниже своей");
    let (s, v) = set_roles(&t, &a.0, srv.id, u.1, &[moder]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn can_set_own_lower_roles() {
    let t = setup().await;
    let (srv, [o, a, ..]) = crew(&t).await;
    let rs = roles(&t, &o.0, srv.id).await;
    let (admin, moder) = (by_name(&rs, "Админ").id, by_name(&rs, "Модератор").id);
    let (s, v) = set_roles(&t, &a.0, srv.id, a.1, &[admin, moder]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let me: Member = serde_json::from_value(v).unwrap();
    assert_eq!((me.role_id, me.role_ids), (admin, vec![admin, moder]));
    assert_eq!(set_roles(&t, &a.0, srv.id, a.1, &[moder]).await.0, StatusCode::FORBIDDEN, "свою высшую снять нельзя");
}

#[tokio::test]
async fn roles_change_publishes_server_upserted() {
    let t = setup().await;
    let (srv, [o, _, _, u]) = crew(&t).await;
    let mut s = Stream::open(&t, &u.0).await;
    let r = create_ok(&t, &o.0, srv.id, "Свежая").await;
    match s.next().await {
        ServerEvent::ServerUpserted { server } => {
            assert_eq!(server.id, srv.id);
            assert!(server.roles.iter().any(|x| x.id == r.id && x.name == "Свежая"));
        }
        e => panic!("{e:?}"),
    }
    // выдача роли — ServerUpserted с моими ролями и MemberUpserted
    set_roles(&t, &o.0, srv.id, u.1, &[r.id]).await;
    let mut got_server = false;
    let mut got_member = false;
    for _ in 0..8 {
        match s.next().await {
            ServerEvent::ServerUpserted { server } if server.id == srv.id => {
                assert_eq!(server.my_role_ids, vec![r.id]);
                got_server = true;
            }
            ServerEvent::MemberUpserted { member, .. } if member.user.id == u.1 => {
                assert_eq!(member.role_ids, vec![r.id]);
                got_member = true;
            }
            _ => {}
        }
        if got_server && got_member {
            break;
        }
    }
    assert!(got_server && got_member);
}

#[tokio::test]
async fn color_out_of_range_rejected() {
    let t = setup().await;
    let (srv, [o, ..]) = crew(&t).await;
    let r = create_ok(&t, &o.0, srv.id, "Цвет").await;
    assert_eq!(patch(&t, &o.0, srv.id, r.id, json!({"color": 0x1000000})).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, v) = patch(&t, &o.0, srv.id, r.id, json!({"color": 0xFFFFFF})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(serde_json::from_value::<Role>(v).unwrap().color, Some(0xFFFFFF));
    let (s, v) = patch(&t, &o.0, srv.id, r.id, json!({"color": null})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(serde_json::from_value::<Role>(v).unwrap().color, None, "null — снять цвет");
}

#[tokio::test]
async fn role_name_validation() {
    let t = setup().await;
    let (srv, [o, ..]) = crew(&t).await;
    let long = "я".repeat(proto::limits::ROLE_NAME_MAX + 1);
    assert_eq!(create(&t, &o.0, srv.id, "   ").await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(create(&t, &o.0, srv.id, &long).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    let ok = "я".repeat(proto::limits::ROLE_NAME_MAX);
    let r = create_ok(&t, &o.0, srv.id, &ok).await;
    assert_eq!(patch(&t, &o.0, srv.id, r.id, json!({"name": long})).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(patch(&t, &o.0, srv.id, r.id, json!({"name": ""})).await.0, StatusCode::UNPROCESSABLE_ENTITY);
}

/// ADMINISTRATOR — все права, кроме удаления сервера и передачи владения.
#[tokio::test]
async fn administrator_cannot_delete_or_transfer_server() {
    let t = setup().await;
    let (srv, [o, a, _, u]) = crew(&t).await;
    let admin = by_name(&roles(&t, &o.0, srv.id).await, "Админ").id;
    let (s, v) = patch(&t, &o.0, srv.id, admin, json!({"permissions": perm::ADMINISTRATOR})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = t.call(Method::PATCH, &format!("/servers/{}", srv.id), Some(&a.0), Some(json!({"name": "Можно"}))).await;
    assert_eq!(s, StatusCode::OK, "ADMINISTRATOR даёт MANAGE_SERVER: {v}");
    assert_eq!(t.call(Method::DELETE, &format!("/servers/{}", srv.id), Some(&a.0), None).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        t.call(Method::POST, &format!("/servers/{}/transfer", srv.id), Some(&a.0), Some(json!({"user_id": u.1}))).await.0,
        StatusCode::FORBIDDEN
    );
    let owner: i64 = sqlx::query_scalar("SELECT owner_id FROM servers WHERE id = ?").bind(srv.id).fetch_one(&t.pool).await.unwrap();
    assert_eq!(owner, o.1);
}

#[tokio::test]
async fn cannot_assign_role_with_bits_i_lack() {
    let t = setup().await;
    let (srv, [o, _, m, u]) = crew(&t).await;
    moderator_manages_roles(&t, &o.0, srv.id).await;
    let low = create_ok(&t, &o.0, srv.id, "Нижняя").await;
    let (s, v) = patch(&t, &o.0, srv.id, low.id, json!({"permissions": perm::MANAGE_SERVER})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(set_roles(&t, &m.0, srv.id, u.1, &[low.id]).await.0, StatusCode::FORBIDDEN, "у модератора нет MANAGE_SERVER");
    let mine = members(&t, &o.0, srv.id).await;
    let own = member_of(&mine, m.1).role_ids.clone();
    let with_low: Vec<i64> = own.iter().copied().chain([low.id]).collect();
    assert_eq!(set_roles(&t, &m.0, srv.id, m.1, &with_low).await.0, StatusCode::FORBIDDEN, "и себе — нельзя");
    let kick = create_ok(&t, &o.0, srv.id, "Кикеры").await;
    let (s, v) = patch(&t, &o.0, srv.id, kick.id, json!({"permissions": perm::KICK})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(set_roles(&t, &m.0, srv.id, u.1, &[kick.id]).await.0, StatusCode::OK, "свои биты — можно");
    let (s, v) = set_roles(&t, &o.0, srv.id, u.1, &[low.id]).await;
    assert_eq!(s, StatusCode::OK, "владельцу — можно: {v}");
}

/// Клиент шлёт правку роли как proto::UpdateRoleRequest: заданы только права — цвет не трогается,
/// а у @everyone права меняются (а не 422 за «color: null»).
#[tokio::test]
async fn proto_update_with_only_perms_keeps_color() {
    let t = setup().await;
    let (srv, [o, ..]) = crew(&t).await;
    let r = create_ok(&t, &o.0, srv.id, "Цветная").await;
    let (s, v) = patch(&t, &o.0, srv.id, r.id, json!({"color": 0x3366FF})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let req = proto::UpdateRoleRequest { permissions: Some(perm::KICK), ..Default::default() };
    let (s, v) = patch(&t, &o.0, srv.id, r.id, serde_json::to_value(&req).unwrap()).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let back: Role = serde_json::from_value(v).unwrap();
    assert_eq!((back.color, back.permissions), (Some(0x3366FF), perm::KICK), "цвет на месте");
    let everyone = by_name(&roles(&t, &o.0, srv.id).await, "@everyone").id;
    let req = proto::UpdateRoleRequest { permissions: Some(perm::EVERYONE_DEFAULT & !perm::SPEAK), ..Default::default() };
    let (s, v) = patch(&t, &o.0, srv.id, everyone, serde_json::to_value(&req).unwrap()).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(by_name(&roles(&t, &o.0, srv.id).await, "@everyone").permissions, perm::EVERYONE_DEFAULT & !perm::SPEAK);
}

/// server_members.role_id указывает на роль, а строки в server_member_roles нет (рассинхрон):
/// удаление роли не должно каскадом выкинуть человека с сервера.
#[tokio::test]
async fn delete_role_keeps_desynced_holder() {
    let t = setup().await;
    let (srv, [o, _, _, u]) = crew(&t).await;
    let r = create_ok(&t, &o.0, srv.id, "Рассинхрон").await;
    sqlx::query("UPDATE server_members SET role_id = ? WHERE server_id = ? AND user_id = ?")
        .bind(r.id)
        .bind(srv.id)
        .bind(u.1)
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(del(&t, &o.0, srv.id, r.id).await, StatusCode::NO_CONTENT);
    let ms = members(&t, &o.0, srv.id).await;
    assert_eq!(ms.len(), 4, "человек остался на сервере");
    let everyone = by_name(&roles(&t, &o.0, srv.id).await, "@everyone").id;
    assert_eq!(db_role_id(&t, srv.id, u.1).await, everyone, "высшая роль пересчитана");
}

/// Создание, правка и удаление роли сначала читают, потом пишут: чужая запись между ними не мешает.
#[tokio::test]
async fn role_changes_survive_concurrent_write() {
    let mut d = setup_on_disk().await;
    let owner = d.t.user("okabe").await;
    let srv = d.t.create_server(&owner.0, "Лаб").await;
    let role = srv.roles.iter().find(|r| r.name == "Модератор").unwrap().id;
    let uri = format!("/servers/{}/roles/{role}", srv.id);
    let created = d.call_with_conflicts(Method::POST, &format!("/servers/{}/roles", srv.id), &owner.0, json!({"name": "Новая"})).await;
    assert_eq!(created.0, StatusCode::CREATED, "{}", created.1);
    let edited = d.call_with_conflicts(Method::PATCH, &uri, &owner.0, json!({"permissions": 0})).await;
    let deleted = d.call_with_conflicts(Method::DELETE, &uri, &owner.0, json!({})).await;
    assert_eq!((edited.0, deleted.0), (StatusCode::OK, StatusCode::NO_CONTENT), "{} {}", edited.1, deleted.1);
    d.close().await;
}

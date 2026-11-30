//! Каналы и категории сервера, доступ к каналам, вход в голос (фаза 9.1).

mod common;

use axum::http::{Method, StatusCode};
use backend::{
    access::Object,
    events::{Audience, publish},
};
use common::*;
use livekit_api::access_token::TokenVerifier;
use proto::{AccessTarget, Category, Channel, ChannelLayout, JoinResponse, Server, ServerEvent, perm};
use serde_json::{Value, json};

async fn layout(t: &T, tok: &str, server: i64) -> ChannelLayout {
    let (s, v) = t.call(Method::GET, &format!("/servers/{server}/channels"), Some(tok), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

async fn new_channel(t: &T, tok: &str, server: i64, body: Value) -> (StatusCode, Value) {
    t.call(Method::POST, &format!("/servers/{server}/channels"), Some(tok), Some(body)).await
}

fn names(l: &ChannelLayout) -> Vec<(&str, Option<i64>)> {
    let mut c: Vec<&Channel> = l.channels.iter().collect();
    c.sort_by_key(|c| c.position);
    c.iter().map(|c| (c.name.as_str(), c.category_id)).collect()
}

/// Два сервера: у okabe «Лаб», у suzuha «Чужой».
async fn two(t: &T) -> ((String, i64), Server, (String, i64), Server) {
    let a = t.user("okabe").await;
    let b = t.user("suzuha").await;
    let sa = t.create_server(&a.0, "Лаб").await;
    let sb = t.create_server(&b.0, "Чужой").await;
    (a, sa, b, sb)
}

#[tokio::test]
async fn default_layout() {
    let t = setup().await;
    let (a, sa, _, _) = two(&t).await;
    let l = layout(&t, &a.0, sa.id).await;
    assert_eq!(names(&l), vec![("general", None), ("General", None)]);
    assert!(l.channels.iter().all(|c| c.server_id == sa.id));
}

#[tokio::test]
async fn other_server_channel_is_404() {
    let t = setup().await;
    let (a, _, b, sb) = two(&t).await;
    let lb = layout(&t, &b.0, sb.id).await;
    let text = lb.channels.iter().find(|c| c.name == "general").unwrap().id;
    let voice = lb.channels.iter().find(|c| c.name == "General").unwrap().id;
    // картинка в чужом чате
    let (s, v, _, _) = t.call_raw(Method::POST, "/uploads", Some(&b.0), include_bytes!("../../client/assets/icon-32.png").to_vec()).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let att = v["id"].as_i64().unwrap();
    let (s, _) = t.call(Method::POST, &format!("/channels/{text}/messages"), Some(&b.0), Some(json!({"content": "x", "attachments": [att]}))).await;
    assert_eq!(s, StatusCode::CREATED);
    for (m, uri, body) in [
        (Method::GET, format!("/channels/{text}/messages"), None),
        (Method::POST, format!("/channels/{text}/messages"), Some(json!({"content": "взлом"}))),
        (Method::POST, format!("/channels/{voice}/join"), None),
        (Method::GET, format!("/attachments/{att}"), None),
        (Method::GET, format!("/servers/{}/channels", sb.id), None),
        (Method::PATCH, format!("/channels/{text}"), Some(json!({"name": "x"}))),
        (Method::DELETE, format!("/channels/{text}"), None),
    ] {
        let (s, _) = t.call(m, &uri, Some(&a.0), body).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{uri}");
    }
}

#[tokio::test]
async fn member_cannot_create_channel_admin_can() {
    let t = setup().await;
    let (a, sa, _, _) = two(&t).await;
    let (member, mid) = t.user("daru").await;
    t.add_member(sa.id, mid, 0).await;
    let (s, _) = new_channel(&t, &member, sa.id, json!({"name": "x", "kind": "text"})).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, v) = new_channel(&t, &a.0, sa.id, json!({"name": "Игры", "kind": "voice", "user_limit": 5})).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let ch: Channel = serde_json::from_value(v).unwrap();
    assert_eq!((ch.server_id, ch.user_limit, ch.position), (sa.id, Some(5), 2));
}

#[tokio::test]
async fn text_channel_limit_rejected() {
    let t = setup().await;
    let (a, sa, _, _) = two(&t).await;
    let (s, _) = new_channel(&t, &a.0, sa.id, json!({"name": "x", "kind": "text", "user_limit": 3})).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = new_channel(&t, &a.0, sa.id, json!({"name": "x", "kind": "voice", "user_limit": 100})).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn rename_and_limit() {
    let t = setup().await;
    let (a, sa, _, _) = two(&t).await;
    let voice = layout(&t, &a.0, sa.id).await.channels.into_iter().find(|c| c.kind == proto::ChannelKind::Voice).unwrap();
    let uri = format!("/channels/{}", voice.id);
    let (s, v) = t.call(Method::PATCH, &uri, Some(&a.0), Some(json!({"name": "Болталка", "user_limit": 4}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = t.call(Method::PATCH, &uri, Some(&a.0), Some(json!({"user_limit": null}))).await;
    assert_eq!(s, StatusCode::OK);
    let ch: Channel = serde_json::from_value(v).unwrap();
    assert_eq!((ch.name.as_str(), ch.user_limit), ("Болталка", None));
}

#[tokio::test]
async fn layout_reorders_and_moves_between_categories() {
    let t = setup().await;
    let (a, sa, _, _) = two(&t).await;
    let (s, v) = t.call(Method::POST, &format!("/servers/{}/categories", sa.id), Some(&a.0), Some(json!({"name": "Голос"}))).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let cat = v["id"].as_i64().unwrap();
    let l = layout(&t, &a.0, sa.id).await;
    let text = l.channels.iter().find(|c| c.name == "general").unwrap().id;
    let voice = l.channels.iter().find(|c| c.name == "General").unwrap().id;
    let (s, v) = t
        .call(Method::PUT, &format!("/servers/{}/layout", sa.id), Some(&a.0), Some(json!({
            "categories": [cat],
            "channels": [{"id": voice, "category_id": cat}, {"id": text}]
        })))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let l = layout(&t, &a.0, sa.id).await;
    assert_eq!(names(&l), vec![("General", Some(cat)), ("general", None)]);
    assert_eq!(l.categories.len(), 1);
}

#[tokio::test]
async fn layout_rejects_foreign_ids() {
    let t = setup().await;
    let (a, sa, b, sb) = two(&t).await;
    let foreign = layout(&t, &b.0, sb.id).await.channels[0].id;
    let mine = layout(&t, &a.0, sa.id).await.channels;
    let (s, _) = t
        .call(Method::PUT, &format!("/servers/{}/layout", sa.id), Some(&a.0), Some(json!({
            "categories": [],
            "channels": [{"id": foreign}, {"id": mine[0].id}, {"id": mine[1].id}]
        })))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = t
        .call(Method::PUT, &format!("/servers/{}/layout", sa.id), Some(&a.0), Some(json!({"categories": [], "channels": [{"id": mine[0].id}]})))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "нужны все каналы сервера");
}

#[tokio::test]
async fn delete_category_keeps_channels() {
    let t = setup().await;
    let (a, sa, _, _) = two(&t).await;
    let (_, v) = t.call(Method::POST, &format!("/servers/{}/categories", sa.id), Some(&a.0), Some(json!({"name": "Текст"}))).await;
    let cat = v["id"].as_i64().unwrap();
    let (s, v) = new_channel(&t, &a.0, sa.id, json!({"name": "мемы", "kind": "text", "category_id": cat})).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (s, _) = t.call(Method::PATCH, &format!("/categories/{cat}"), Some(&a.0), Some(json!({"name": "Болтовня"}))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = t.call(Method::DELETE, &format!("/categories/{cat}"), Some(&a.0), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let l = layout(&t, &a.0, sa.id).await;
    assert!(l.categories.is_empty());
    assert_eq!(l.channels.len(), 3);
    assert!(l.channels.iter().all(|c| c.category_id.is_none()));
}

#[tokio::test]
async fn join_room_name_and_limit() {
    let t = setup().await;
    let (a, sa, _, _) = two(&t).await;
    let (b, bid) = t.user("daru").await;
    t.add_member(sa.id, bid, 0).await;
    let voice = layout(&t, &a.0, sa.id).await.channels.into_iter().find(|c| c.kind == proto::ChannelKind::Voice).unwrap();
    let room = format!("srv-{}-ch-{}", sa.id, voice.id);
    let (s, v) = t.call(Method::POST, &format!("/channels/{}/join", voice.id), Some(&b), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let j: JoinResponse = serde_json::from_value(v).unwrap();
    assert_eq!(j.room, room);
    let claims = TokenVerifier::with_api_key(LK_KEY, LK_SECRET).verify(&j.livekit_token).unwrap();
    assert_eq!(claims.video.room, room);
    assert_eq!(claims.name, "daru");
    // лимит 1, внутри уже okabe → daru не пускаем
    t.call(Method::PATCH, &format!("/channels/{}", voice.id), Some(&a.0), Some(json!({"user_limit": 1}))).await;
    t.set_voice(&room, &[a.1]).await;
    let (s, v) = t.call(Method::POST, &format!("/channels/{}/join", voice.id), Some(&b), None).await;
    assert_eq!((s, err(&v)), (StatusCode::CONFLICT, "channel_full".to_string()));
    // тот, кто уже внутри (переподключение), проходит
    let (s, _) = t.call(Method::POST, &format!("/channels/{}/join", voice.id), Some(&a.0), None).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn delete_voice_channel_clears_room() {
    let t = setup().await;
    let (a, sa, _, _) = two(&t).await;
    let voice = layout(&t, &a.0, sa.id).await.channels.into_iter().find(|c| c.kind == proto::ChannelKind::Voice).unwrap();
    let room = format!("srv-{}-ch-{}", sa.id, voice.id);
    t.set_voice(&room, &[a.1]).await;
    let (s, _) = t.call(Method::DELETE, &format!("/channels/{}", voice.id), Some(&a.0), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    eventually("выкинут", || t.removed() == vec![(room.clone(), a.1.to_string())]).await;
}

#[tokio::test]
async fn legacy_get_channels_returns_server_1() {
    let t = setup().await;
    let admin = t.admin().await;
    let (s, v) = t.call(Method::POST, "/channels", Some(&admin), Some(json!({"name": "Общий", "kind": "voice"}))).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (other, _) = t.user("suzuha").await;
    let srv = t.create_server(&other, "Чужой").await;
    let _ = srv;
    let (s, v) = t.call(Method::GET, "/channels", Some(&admin), None).await;
    assert_eq!(s, StatusCode::OK);
    let list: Vec<Channel> = serde_json::from_value(v).unwrap();
    assert_eq!(list.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["Общий"]);
    let (s, v) = t.call(Method::GET, "/channels", Some(&other), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, json!([]), "не участник сервера №1 — пусто");
}

/// Старый запрос создаёт канал вне категории, даже если категория указана и права в ней есть.
#[tokio::test]
async fn legacy_create_ignores_category() {
    let s = stage().await;
    let cat = s.category("Категория").await;
    set_row(&s.t, Object::Category(cat), s.everyone, 0, perm::VIEW_CHANNEL).await;
    let body = json!({"name": "старый", "kind": "text", "category_id": cat});
    for tok in [&s.owner.0, &s.admin.0] {
        let (code, v) = s.t.call(Method::POST, "/channels", Some(tok), Some(body.clone())).await;
        assert_eq!(code, StatusCode::CREATED, "{v}");
        let ch: Channel = serde_json::from_value(v).unwrap();
        assert_eq!((ch.category_id, ch.synced, ch.private), (None, false, false));
        assert!(s.access(Object::Channel(ch.id)).await.overwrites.is_empty());
    }
    let stranger = s.t.user("suzuha").await;
    assert_eq!(s.status(&stranger.0, Method::POST, "/channels", Some(body)).await, StatusCode::FORBIDDEN, "не участник");
}

// ---------------------------------------------------------------- права: создание, перенос, удаление

async fn new_category(s: &S, tok: &str, body: Value) -> (StatusCode, Value) {
    s.t.call(Method::POST, &format!("/servers/{}/categories", s.srv), Some(tok), Some(body)).await
}

fn created<D: serde::de::DeserializeOwned>((code, v): (StatusCode, Value)) -> D {
    assert_eq!(code, StatusCode::CREATED, "{v}");
    serde_json::from_value(v).unwrap()
}

async fn put_layout(s: &S, tok: &str, categories: &[i64], channels: &[(i64, Option<i64>)]) -> (StatusCode, Value) {
    let channels: Vec<Value> = channels.iter().map(|(id, cat)| json!({"id": id, "category_id": cat})).collect();
    let body = json!({"categories": categories, "channels": channels});
    s.t.call(Method::PUT, &format!("/servers/{}/layout", s.srv), Some(tok), Some(body)).await
}

/// Перенести один канал в категорию (или из категорий), не меняя порядка.
async fn move_to(s: &S, tok: &str, ch: i64, category: Option<i64>) -> (StatusCode, Value) {
    let l = layout(&s.t, tok, s.srv).await;
    let categories: Vec<i64> = l.categories.iter().map(|c| c.id).collect();
    let channels: Vec<_> = l.channels.iter().map(|c| (c.id, if c.id == ch { category } else { c.category_id })).collect();
    put_layout(s, tok, &categories, &channels).await
}

/// Категории (id, номер) и каналы (id, категория, номер) по порядку — как в базе.
type Order = (Vec<(i64, i64)>, Vec<(i64, Option<i64>, i64)>);

async fn order(s: &S) -> Order {
    let categories = sqlx::query_as("SELECT id, position FROM channel_categories ORDER BY position, id").fetch_all(&s.t.pool).await.unwrap();
    let channels = sqlx::query_as("SELECT id, category_id, position FROM channels ORDER BY position, id").fetch_all(&s.t.pool).await.unwrap();
    (categories, channels)
}

#[tokio::test]
async fn create_in_category_copies_and_links() {
    let s = stage().await;
    let cat = s.category("Категория").await;
    let (category, me) = (Object::Category(cat), AccessTarget::User(s.user.1));
    set_row(&s.t, category, s.everyone, 0, perm::SEND_MESSAGES).await;
    set_row(&s.t, category, me, perm::CONNECT, perm::ADD_REACTIONS).await;
    let ch: Channel = created(new_channel(&s.t, &s.admin.0, s.srv, json!({"name": "внутри", "kind": "text", "category_id": cat})).await);
    assert!(ch.synced && !ch.private);
    let obj = Object::Channel(ch.id);
    assert_eq!(s.access(obj).await.overwrites, s.access(category).await.overwrites, "и биты другого типа канала");
    ok_info(s.patch(&s.owner.0, category, me, [0, 0, perm::ADD_REACTIONS]).await);
    assert_eq!(s.row(obj, me).await, Some((perm::CONNECT, 0)), "меняется вместе с категорией");

    let outside: Channel = created(new_channel(&s.t, &s.admin.0, s.srv, json!({"name": "снаружи", "kind": "text"})).await);
    assert!(!outside.synced);
    assert!(s.access(Object::Channel(outside.id)).await.overwrites.is_empty());
}

#[tokio::test]
async fn create_private_is_never_public() {
    let s = stage().await;
    let (open, closed) = (s.category("Открытая").await, s.category("Закрытая").await);
    let author = AccessTarget::User(s.admin.1);
    ok_info(s.private(&s.admin.0, Object::Category(closed), true).await);
    let mut stream = Stream::open(&s.t, &s.user.0).await;
    let mut ids = Vec::new();
    for (category, synced) in [(None, false), (Some(open), false), (Some(closed), true)] {
        for kind in ["text", "voice"] {
            let body = json!({"name": "тайна", "kind": kind, "category_id": category, "private": true});
            let ch: Channel = created(new_channel(&s.t, &s.admin.0, s.srv, body).await);
            assert!(ch.private);
            assert_eq!(ch.synced, synced, "{category:?}: связь снимает только изменение прав");
            let info = s.access(Object::Channel(ch.id)).await;
            assert!(info.private && info.private_set);
            assert_eq!(info.overwrites.len(), 2, "@everyone и автор");
            let want = perm::VIEW_CHANNEL | if kind == "voice" || synced { perm::CONNECT } else { 0 };
            assert_eq!(s.row(Object::Channel(ch.id), author).await, Some((want, 0)));
            ids.push(ch.id);
        }
    }
    let seen = s.visible(&s.admin.0).await;
    assert!(ids.iter().all(|id| seen.contains(id)), "автор видит свои каналы");
    assert_eq!(s.visible(&s.user.0).await, vec![s.text, s.voice]);

    publish(&s.t.state, Audience::User(s.user.1), ServerEvent::FriendsChanged);
    let mut layouts = 0;
    loop {
        match stream.next().await {
            ServerEvent::FriendsChanged => break,
            ServerEvent::LayoutChanged { layout, .. } => {
                assert!(layout.channels.iter().all(|c| !ids.contains(&c.id)), "{layout:?}");
                layouts += 1;
            }
            ServerEvent::Voice { roster, .. } => assert_eq!(roster.channel_id, s.voice),
            e => assert!(matches!(e, ServerEvent::Presence { .. }), "{e:?}"),
        }
    }
    assert_eq!(layouts, 6);
}

#[tokio::test]
async fn create_private_needs_manage_roles() {
    let s = stage().await;
    let cat = s.category("Категория").await;
    let category = Object::Category(cat);
    let (admins, me) = (role_at(&s.t, s.srv, 2).await, AccessTarget::User(s.user.1));
    let body = |category: Option<i64>, private: bool| json!({"name": "новый", "kind": "text", "category_id": category, "private": private});
    let create = async |tok: &str, category, private| new_channel(&s.t, tok, s.srv, body(category, private)).await.0;

    set_row(&s.t, category, admins, 0, perm::MANAGE_ROLES).await;
    let before = (order(&s).await, s.dump().await);
    assert_eq!(create(&s.admin.0, Some(cat), true).await, StatusCode::FORBIDDEN, "право нужно в категории");
    assert_eq!((order(&s).await, s.dump().await), before);
    assert_eq!(create(&s.admin.0, Some(cat), false).await, StatusCode::CREATED);
    assert_eq!(create(&s.admin.0, None, true).await, StatusCode::CREATED, "вне категории — право сервера");

    set_role_perms(&s.t, admins, perm::MANAGE_CHANNELS).await;
    set_row(&s.t, category, admins, perm::MANAGE_ROLES, 0).await;
    let before = (order(&s).await, s.dump().await);
    assert_eq!(create(&s.admin.0, None, true).await, StatusCode::FORBIDDEN);
    assert_eq!(s.status(&s.admin.0, Method::POST, "/channels", Some(body(None, true))).await, StatusCode::FORBIDDEN, "старый запрос");
    assert_eq!(new_category(&s, &s.admin.0, json!({"name": "x", "private": true})).await.0, StatusCode::FORBIDDEN);
    // права есть, но без единой роли @everyone менять нельзя: канал не остаётся ни открытым, ни закрытым
    set_row(&s.t, category, me, perm::MANAGE_CHANNELS | perm::MANAGE_ROLES, 0).await;
    let before = (before.0, s.dump().await);
    assert_eq!(create(&s.user.0, Some(cat), true).await, StatusCode::FORBIDDEN);
    assert_eq!((order(&s).await, s.dump().await), before);
    assert_eq!(create(&s.admin.0, Some(cat), true).await, StatusCode::CREATED);
    assert_eq!(new_category(&s, &s.admin.0, json!({"name": "x"})).await.0, StatusCode::CREATED);
}

#[tokio::test]
async fn create_private_category() {
    let s = stage().await;
    let cat: Category = created(new_category(&s, &s.admin.0, json!({"name": "Закрытая", "private": true})).await);
    assert!(cat.private);
    let obj = Object::Category(cat.id);
    assert_eq!(s.row(obj, s.everyone).await, Some((0, perm::VIEW_CHANNEL)));
    assert_eq!(s.row(obj, AccessTarget::User(s.admin.1)).await, Some((perm::VIEW_CHANNEL | perm::CONNECT, 0)));
    assert!(layout(&s.t, &s.user.0, s.srv).await.categories.is_empty());
    assert_eq!(layout(&s.t, &s.admin.0, s.srv).await.categories, vec![cat]);
    // владельцу личная строка не нужна, а открытая категория создаётся без строк
    let own: Category = created(new_category(&s, &s.owner.0, json!({"name": "Владельца", "private": true})).await);
    assert_eq!(s.access(Object::Category(own.id)).await.overwrites.len(), 1);
    let open: Category = created(new_category(&s, &s.admin.0, json!({"name": "Открытая"})).await);
    assert!(!open.private && s.access(Object::Category(open.id)).await.overwrites.is_empty());
}

/// Управляющий каналами без «Видеть каналы» на сервере создаёт канал, которого сам не видит: это успех.
#[tokio::test]
async fn create_without_view_outside_category() {
    let s = stage().await;
    set_role_perms(&s.t, s.everyone, perm::EVERYONE_DEFAULT & !perm::VIEW_CHANNEL).await;
    set_role_perms(&s.t, role_at(&s.t, s.srv, 2).await, perm::MANAGE_CHANNELS | perm::MANAGE_ROLES).await;
    let ch: Channel = created(new_channel(&s.t, &s.admin.0, s.srv, json!({"name": "x", "kind": "text"})).await);
    assert_eq!((ch.my_perms, ch.private, ch.position), (Some(0), true, 0), "номер не считает скрытые каналы");
    let cat: Category = created(new_category(&s, &s.admin.0, json!({"name": "x"})).await);
    assert_eq!((cat.my_perms, cat.position), (Some(0), 0));
    let before = (order(&s).await, s.dump().await);
    assert!(!new_channel(&s.t, &s.admin.0, s.srv, json!({"name": "y", "kind": "text", "private": true})).await.0.is_success());
    assert!(!new_category(&s, &s.admin.0, json!({"name": "y", "private": true})).await.0.is_success());
    assert_eq!((order(&s).await, s.dump().await), before);
}

#[tokio::test]
async fn move_keeps_access_and_unlinks() {
    let s = stage().await;
    let (closed, open) = (s.category("Закрытая").await, s.category("Открытая").await);
    ok_info(s.private(&s.owner.0, Object::Category(closed), true).await);
    let (moved, taken_out) = (s.channel("переносят", "text", Some(closed)).await, s.channel("выносят", "voice", Some(closed)).await);
    let me = AccessTarget::User(s.user.1);
    let check = async |ch: i64, category: Option<i64>, what: &str| {
        let info = s.access(Object::Channel(ch)).await;
        assert!(info.private && info.private_set && !info.synced, "{what}: {info:?}");
        assert_eq!(info.overwrites.len(), 1, "{what}: {info:?}");
        assert!(!s.visible(&s.user.0).await.contains(&ch), "{what}");
        let l = layout(&s.t, &s.owner.0, s.srv).await;
        assert_eq!(l.channels.iter().find(|c| c.id == ch).unwrap().category_id, category, "{what}");
    };
    assert!(s.access(Object::Channel(moved)).await.synced && s.access(Object::Channel(taken_out)).await.synced);

    assert_eq!(move_to(&s, &s.owner.0, moved, Some(open)).await.0, StatusCode::OK);
    check(moved, Some(open), "в открытой категории").await;
    ok_info(s.patch(&s.owner.0, Object::Category(open), me, [perm::VIEW_CHANNEL, 0, 0]).await);
    check(moved, Some(open), "после правки открытой").await;
    assert_eq!(move_to(&s, &s.owner.0, moved, Some(closed)).await.0, StatusCode::OK);
    check(moved, Some(closed), "вернулся").await;
    ok_info(s.patch(&s.owner.0, Object::Category(closed), me, [perm::VIEW_CHANNEL, 0, 0]).await);
    check(moved, Some(closed), "после правки закрытой").await;
    assert_eq!(s.row(Object::Channel(taken_out), me).await, Some((perm::VIEW_CHANNEL, 0)), "связанный изменился");
    ok_info(s.del(&s.owner.0, Object::Category(closed), me).await);

    assert_eq!(move_to(&s, &s.owner.0, taken_out, None).await.0, StatusCode::OK);
    check(taken_out, None, "вне категорий").await;
    assert_eq!(move_to(&s, &s.owner.0, taken_out, Some(open)).await.0, StatusCode::OK);
    ok_info(s.del(&s.owner.0, Object::Category(open), me).await);
    check(taken_out, Some(open), "из никакой в открытую").await;
}

#[tokio::test]
async fn reorder_inside_category_keeps_link() {
    let s = stage().await;
    let cat = s.category("Категория").await;
    let (a, b) = (s.channel("а", "text", Some(cat)).await, s.channel("б", "text", Some(cat)).await);
    let before = s.dump().await;
    let channels = [(s.voice, None), (b, Some(cat)), (a, Some(cat)), (s.text, None)];
    let (code, v) = put_layout(&s, &s.admin.0, &[cat], &channels).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    let l: ChannelLayout = serde_json::from_value(v).unwrap();
    assert_eq!(l.channels.iter().map(|c| (c.id, c.synced)).collect::<Vec<_>>(), vec![(s.voice, false), (b, true), (a, true), (s.text, false)]);
    assert_eq!(s.dump().await, before);
}

#[tokio::test]
async fn move_needs_rights_in_channel_and_target() {
    let s = stage().await;
    let (from, to, by_child) = (s.category("Откуда").await, s.category("Куда").await, s.category("Видна из-за канала").await);
    let (ch, child) = (s.channel("переносят", "text", Some(from)).await, s.channel("внутри", "text", Some(by_child)).await);
    let admins = role_at(&s.t, s.srv, 2).await;
    set_row(&s.t, Object::Category(by_child), s.everyone, 0, perm::VIEW_CHANNEL).await;
    let l = layout(&s.t, &s.admin.0, s.srv).await;
    assert_eq!(l.categories.iter().find(|c| c.id == by_child).unwrap().my_perms, Some(0));
    let before = (order(&s).await, s.dump().await.1);
    let refused = async |tok: &str, channel: i64, target: Option<i64>, what: &str| {
        // вместе с запрещённым переносом — обычная перестановка: она тоже не применяется
        let mut channels: Vec<_> = l.channels.iter().rev().map(|c| (c.id, c.category_id)).collect();
        channels.iter_mut().find(|c| c.0 == channel).unwrap().1 = target;
        let (code, v) = put_layout(&s, tok, &[by_child, to, from], &channels).await;
        assert_eq!((code, err(&v)), (StatusCode::FORBIDDEN, "forbidden".to_string()), "{what}: {v}");
        assert_eq!((order(&s).await, s.dump().await.1), before, "{what}");
    };
    refused(&s.user.0, ch, Some(to), "без права на сервере").await;
    refused(&s.admin.0, ch, Some(by_child), "категория видна только из-за канала").await;
    set_row(&s.t, Object::Category(to), admins, 0, perm::MANAGE_CHANNELS).await;
    refused(&s.admin.0, ch, Some(to), "нет права в новой категории").await;
    set_row(&s.t, Object::Category(to), admins, 0, 0).await;
    set_row(&s.t, Object::Channel(ch), admins, 0, perm::MANAGE_CHANNELS).await;
    refused(&s.admin.0, ch, Some(to), "нет права в канале").await;
    refused(&s.admin.0, ch, None, "вынос тоже требует права в канале").await;
    // без переноса права в самих каналах не нужны, право в прежней категории — тоже
    let same: Vec<_> = l.channels.iter().rev().map(|c| (c.id, c.category_id)).collect();
    assert_eq!(put_layout(&s, &s.admin.0, &[by_child, to, from], &same).await.0, StatusCode::OK);
    set_row(&s.t, Object::Channel(ch), admins, 0, 0).await;
    set_row(&s.t, Object::Category(from), admins, 0, perm::MANAGE_CHANNELS).await;
    assert_eq!(move_to(&s, &s.admin.0, ch, Some(to)).await.0, StatusCode::OK);
    assert_eq!(move_to(&s, &s.admin.0, child, None).await.0, StatusCode::OK);
}

#[tokio::test]
async fn layout_preserves_hidden() {
    let s = stage().await;
    let (c1, hidden_cat, c2) = (s.category("Первая").await, s.category("Тайная").await, s.category("Вторая").await);
    let hidden = s.channel("тайна", "text", Some(hidden_cat)).await;
    let hidden_inside = s.channel("тайна в видимой", "voice", Some(c1)).await;
    let last = s.channel("последний", "text", Some(c2)).await;
    for obj in [Object::Category(hidden_cat), Object::Channel(hidden), Object::Channel(hidden_inside)] {
        set_row(&s.t, obj, s.everyone, 0, perm::VIEW_CHANNEL).await;
    }
    assert_eq!(s.visible(&s.admin.0).await, vec![s.text, s.voice, last]);
    let before = (order(&s).await, s.dump().await);
    let good = [(last, Some(c2)), (s.text, None), (s.voice, Some(c1))];
    let with = |extra: (i64, Option<i64>)| [&good[..], &[extra]].concat();
    let (code, missing) = put_layout(&s, &s.admin.0, &[c2, c1], &with((MISSING, None))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    for (what, categories, channels) in [
        ("скрытый канал", vec![c2, c1], with((hidden, None))),
        ("скрытый канал на своём месте", vec![c2, c1], with((hidden_inside, Some(c1)))),
        ("скрытая категория", vec![c2, c1, hidden_cat], good.to_vec()),
        ("перенос в скрытую категорию", vec![c2, c1], vec![(last, Some(hidden_cat)), good[1], good[2]]),
        ("перенос в несуществующую", vec![c2, c1], vec![(last, Some(MISSING)), good[1], good[2]]),
        ("пропущен видимый канал", vec![c2, c1], good[..2].to_vec()),
        ("скрытый вместо видимого", vec![c2, c1], vec![good[0], good[1], (hidden, None)]),
        ("пропущена видимая категория", vec![c2], good.to_vec()),
        ("повтор канала", vec![c2, c1], with(good[0])),
        ("повтор категории", vec![c2, c1, c2], good.to_vec()),
    ] {
        assert_eq!(put_layout(&s, &s.admin.0, &categories, &channels).await, (code, missing.clone()), "{what}");
        assert_eq!((order(&s).await, s.dump().await), before, "{what}");
    }
    let (code, v) = put_layout(&s, &s.admin.0, &[c2, c1], &good).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    let l: ChannelLayout = serde_json::from_value(v).unwrap();
    assert_eq!(l.channels.iter().map(|c| c.id).collect::<Vec<_>>(), vec![last, s.text, s.voice]);
    let (categories, channels) = order(&s).await;
    assert_eq!(categories, vec![(c2, 0), (hidden_cat, 1), (c1, 2)]);
    let want = [(last, Some(c2)), (s.text, None), (hidden, Some(hidden_cat)), (hidden_inside, Some(c1)), (s.voice, Some(c1))];
    assert_eq!(channels, want.into_iter().zip(0..).map(|((id, cat), n)| (id, cat, n)).collect::<Vec<_>>());
    assert_eq!(s.dump().await, before.1, "права и связь скрытых не изменились");
}

/// Номера у каждого идут подряд: пропуск выдал бы скрытый канал или категорию. В ответах — те же номера.
#[tokio::test]
async fn positions_do_not_reveal_hidden() {
    let s = stage().await;
    let (hidden_cat, cat) = (s.category("Тайная").await, s.category("Видимая").await);
    let last = s.channel("последний", "text", Some(cat)).await;
    for obj in [Object::Category(hidden_cat), Object::Channel(s.text)] {
        set_row(&s.t, obj, s.everyone, 0, perm::VIEW_CHANNEL).await;
    }
    // одинаковые номера в базе: порядок — по id
    sqlx::query("UPDATE channels SET position = 7 WHERE id IN (?, ?)").bind(s.voice).bind(last).execute(&s.t.pool).await.unwrap();
    let positions = |l: &ChannelLayout| -> [Vec<(i64, i32)>; 2] {
        [l.categories.iter().map(|c| (c.id, c.position)).collect(), l.channels.iter().map(|c| (c.id, c.position)).collect()]
    };
    let mut want = [vec![(cat, 0)], vec![(s.voice, 0), (last, 1)]];
    assert_eq!(positions(&layout(&s.t, &s.admin.0, s.srv).await), want);
    assert_eq!(positions(&layout(&s.t, &s.owner.0, s.srv).await)[1], vec![(s.text, 0), (s.voice, 1), (last, 2)]);
    let (_, v) = s.t.call(Method::GET, "/channels", Some(&s.admin.0), None).await;
    let old: Vec<Channel> = serde_json::from_value(v).unwrap();
    assert_eq!(old.iter().map(|c| (c.id, c.position)).collect::<Vec<_>>(), want[1]);

    let mut stream = Stream::open(&s.t, &s.admin.0).await;
    let (code, v) = s.t.call(Method::PATCH, &format!("/channels/{last}"), Some(&s.admin.0), Some(json!({"name": "новое"}))).await;
    assert_eq!((code, &v["position"]), (StatusCode::OK, &json!(1)), "{v}");
    let event = loop {
        if let ServerEvent::LayoutChanged { layout, .. } = stream.next().await {
            break layout;
        }
    };
    assert_eq!(positions(&event), want);
    let ch: Channel = created(new_channel(&s.t, &s.admin.0, s.srv, json!({"name": "ещё", "kind": "text"})).await);
    let c: Category = created(new_category(&s, &s.admin.0, json!({"name": "Ещё"})).await);
    assert_eq!((ch.position, c.position), (2, 1));
    want[0].push((c.id, 1));
    want[1].push((ch.id, 2));
    let (code, v) = s.t.call(Method::PATCH, &format!("/categories/{cat}"), Some(&s.admin.0), Some(json!({"name": "новая"}))).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(positions(&serde_json::from_value(v).unwrap()), want);
    let (code, v) = put_layout(&s, &s.admin.0, &[c.id, cat], &[(ch.id, None), (s.voice, None), (last, Some(cat))]).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(positions(&serde_json::from_value(v).unwrap()), [vec![(c.id, 0), (cat, 1)], vec![(ch.id, 0), (s.voice, 1), (last, 2)]]);
}

#[tokio::test]
async fn delete_category_keeps_private_channels_hidden() {
    let s = stage().await;
    let cat = s.category("Закрытая").await;
    ok_info(s.private(&s.admin.0, Object::Category(cat), true).await);
    let (linked, hidden, own) = (s.channel("а", "text", Some(cat)).await, s.channel("б", "voice", Some(cat)).await, s.channel("в", "text", Some(cat)).await);
    // «б» связан, но автору удаления не виден; у «в» — свои права
    set_row(&s.t, Object::Channel(hidden), AccessTarget::User(s.admin.1), 0, 0).await;
    ok_info(s.patch(&s.owner.0, Object::Channel(own), s.everyone, [0, perm::SEND_MESSAGES, 0]).await);
    let seen = s.visible(&s.admin.0).await;
    assert!(seen.contains(&linked) && !seen.contains(&hidden));
    let (mut rows, links) = s.dump().await;
    assert_eq!(links.iter().filter(|(_, on)| *on).map(|(id, _)| *id).collect::<Vec<_>>(), vec![linked, hidden]);
    assert_eq!(s.status(&s.admin.0, Method::DELETE, &format!("/categories/{cat}"), None).await, StatusCode::NO_CONTENT);
    rows.retain(|r| r.0.starts_with("ch"));
    assert_eq!(s.dump().await, (rows, links.into_iter().map(|(id, _)| (id, false)).collect()), "строки прежние, связи нет");
    assert!(order(&s).await.1.iter().all(|(_, category, _)| category.is_none()));
    assert_eq!(s.visible(&s.user.0).await, vec![s.text, s.voice]);
    assert_eq!(s.visible(&s.admin.0).await, seen);
    // новая категория их не открывает
    let open = s.category("Открытая").await;
    assert_eq!(move_to(&s, &s.owner.0, linked, Some(open)).await.0, StatusCode::OK);
    ok_info(s.patch(&s.owner.0, Object::Category(open), s.everyone, [perm::VIEW_CHANNEL, 0, 0]).await);
    assert_eq!(s.visible(&s.user.0).await, vec![s.text, s.voice]);
}

#[tokio::test]
async fn category_rename_ignores_private() {
    let s = stage().await;
    let (open, closed) = (s.category("Открытая").await, s.category("Закрытая").await);
    ok_info(s.private(&s.owner.0, Object::Category(closed), true).await);
    let before = s.dump().await;
    for (cat, private) in [(open, true), (closed, false), (closed, true)] {
        let body = Some(json!({"name": "новая", "private": private}));
        assert_eq!(s.status(&s.owner.0, Method::PATCH, &format!("/categories/{cat}"), body).await, StatusCode::OK);
        assert_eq!(s.dump().await, before);
    }
}

/// Проверки и запись — одна транзакция с правом записи: чужая запись посреди запроса ему не мешает.
#[tokio::test]
async fn channel_changes_survive_concurrent_write() {
    let mut d = setup_on_disk().await;
    let owner = d.t.user("okabe").await;
    let srv = d.t.create_server(&owner.0, "Лаб").await.id;
    let tok = &owner.0;
    let (code, v) = d.call_with_conflicts(Method::POST, &format!("/servers/{srv}/categories"), tok, json!({"name": "К", "private": true})).await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    let cat = v["id"].as_i64().unwrap();
    let body = json!({"name": "к", "kind": "text", "category_id": cat, "private": true});
    let (code, v) = d.call_with_conflicts(Method::POST, &format!("/servers/{srv}/channels"), tok, body).await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    let ch = v["id"].as_i64().unwrap();
    let l = layout(&d.t, tok, srv).await;
    let channels: Vec<Value> = l.channels.iter().rev().map(|c| json!({"id": c.id})).collect();
    for (m, uri, body, want) in [
        (Method::PATCH, format!("/channels/{ch}"), json!({"name": "н"}), StatusCode::OK),
        (Method::PATCH, format!("/categories/{cat}"), json!({"name": "н"}), StatusCode::OK),
        (Method::PUT, format!("/servers/{srv}/layout"), json!({"categories": [cat], "channels": channels}), StatusCode::OK),
        (Method::DELETE, format!("/categories/{cat}"), json!({}), StatusCode::NO_CONTENT),
        (Method::DELETE, format!("/channels/{ch}"), json!({}), StatusCode::NO_CONTENT),
    ] {
        let (code, v) = d.call_with_conflicts(m.clone(), &uri, tok, body).await;
        assert_eq!(code, want, "{m} {uri}: {v}");
    }
    d.close().await;
}

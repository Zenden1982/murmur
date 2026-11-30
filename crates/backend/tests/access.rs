//! Доступ к каналам (роли, этап 2): канал, которого человек не видит, для него не существует; права считаются в канале.

mod common;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use backend::access::{Access, Object};
use common::*;
use proto::{AccessTarget, Channel, ChannelLayout, ServerEvent, VoiceRoster, perm};
use serde_json::{Value, json};
use tower::ServiceExt;

/// Все запросы про канал, его сообщения и вложения.
fn requests(text: i64, voice: i64, messages: [i64; 2], attachments: [i64; 2], someone: i64) -> Vec<(Method, String, Option<Value>)> {
    let mut v = vec![
        (Method::GET, format!("/channels/{text}/messages"), None),
        (Method::GET, format!("/channels/{text}/messages?before=1000"), None),
        (Method::GET, format!("/channels/{text}/messages?after=0"), None),
        (Method::POST, format!("/channels/{text}/messages"), Some(json!({"content": "взлом"}))),
        (Method::POST, format!("/channels/{text}/read"), Some(json!({"message_id": 1}))),
        (Method::POST, format!("/channels/{text}/join"), None),
        (Method::POST, format!("/channels/{voice}/join"), None),
        (Method::GET, format!("/channels/{voice}/messages"), None),
        (Method::POST, format!("/channels/{text}/summon"), Some(json!({"user_id": someone}))),
        (Method::POST, format!("/channels/{voice}/summon"), Some(json!({"user_id": someone}))),
    ];
    for ch in [text, voice] {
        v.push((Method::GET, format!("/channels/{ch}/viewers"), None));
        v.push((Method::PATCH, format!("/channels/{ch}"), Some(json!({"name": "взлом"}))));
        v.push((Method::DELETE, format!("/channels/{ch}"), None));
    }
    for a in attachments {
        v.push((Method::GET, format!("/attachments/{a}"), None));
    }
    for m in messages {
        v.push((Method::PUT, format!("/messages/{m}/reactions/fire"), None));
        v.push((Method::PUT, format!("/messages/{m}/reactions/heart"), None));
        v.push((Method::DELETE, format!("/messages/{m}/reactions/fire"), None));
        v.push((Method::DELETE, format!("/messages/{m}"), None));
    }
    v
}

#[tokio::test]
async fn hidden_channel_is_404_everywhere() {
    let s = stage().await;
    assert_eq!(s.srv, 1, "старый GET /channels отдаёт сервер №1");
    // пока канал открыт: сообщения с файлами — владельца и свои у каждого; у всех стоит реакция
    let (a0, a1, a2) = (s.upload(&s.owner.0).await, s.upload(&s.user.0).await, s.upload(&s.admin.0).await);
    let theirs = s.say(&s.owner.0, s.text, &[a0]).await.id;
    let own = [(&s.user.0, s.say(&s.user.0, s.text, &[a1]).await.id, a1), (&s.admin.0, s.say(&s.admin.0, s.text, &[a2]).await.id, a2)];
    s.say(&s.owner.0, s.text, &[]).await; // непрочитанное для обоих
    for (tok, mine, _) in own {
        for m in [theirs, mine] {
            assert_eq!(s.status(tok, Method::PUT, &format!("/messages/{m}/reactions/fire"), None).await, StatusCode::NO_CONTENT);
        }
        assert!(s.unread(tok).await.contains(&s.text));
    }
    s.t.set_voice(&s.room(s.voice), &[s.owner.1]).await;
    assert_eq!(s.rosters(&s.user.0).await.len(), 1);

    for ch in [s.text, s.voice] {
        set_row(&s.t, Object::Channel(ch), s.everyone, 0, perm::VIEW_CHANNEL).await;
    }
    for (tok, mine, file) in own {
        let hidden = requests(s.text, s.voice, [theirs, mine], [a0, file], s.owner.1);
        let missing = requests(MISSING, MISSING, [MISSING; 2], [MISSING; 2], s.owner.1);
        for ((m, uri, body), (_, gone, _)) in hidden.into_iter().zip(missing) {
            let (code, v) = s.t.call(m.clone(), &uri, Some(tok), body.clone()).await;
            assert_eq!((code, err(&v)), (StatusCode::NOT_FOUND, "not_found".to_string()), "{m} {uri}: {v}");
            assert_eq!(s.t.call(m, &gone, Some(tok), body).await, (code, v), "{uri}: ответ как у несуществующего");
        }
        assert!(s.visible(tok).await.is_empty(), "канала нет в раскладке");
        let (code, v) = s.t.call(Method::GET, "/channels", Some(tok), None).await;
        assert_eq!((code, v), (StatusCode::OK, json!([])), "и в старом списке каналов");
        assert!(s.unread(tok).await.is_empty());
        assert!(s.rosters(tok).await.is_empty());
    }
    // ничего не изменилось
    let h = s.history(&s.owner.0, s.text, "").await;
    assert_eq!(h.len(), 4);
    assert!(h[..3].iter().all(|m| m.reactions.len() == 1 && m.reactions[0].name == "fire"));
    assert_eq!(h[0].reactions[0].users, vec![s.user.1, s.admin.1]);
    assert_eq!(s.visible(&s.owner.0).await, vec![s.text, s.voice]);
    assert_eq!(s.rosters(&s.owner.0).await, vec![VoiceRoster { channel_id: s.voice, user_ids: vec![s.owner.1] }]);
}

#[tokio::test]
async fn viewers_lists_who_sees_channel() {
    let s = stage().await;
    let uri = format!("/channels/{}/viewers", s.voice);
    let get = async |tok: &str| s.t.call(Method::GET, &uri, Some(tok), None).await;
    assert_eq!(get(&s.user.0).await, (StatusCode::OK, json!([s.owner.1, s.user.1, s.admin.1])));
    set_row(&s.t, Object::Channel(s.voice), s.everyone, 0, perm::VIEW_CHANNEL).await;
    set_row(&s.t, Object::Channel(s.voice), AccessTarget::User(s.user.1), perm::VIEW_CHANNEL, 0).await;
    assert_eq!(get(&s.user.0).await, (StatusCode::OK, json!([s.owner.1, s.user.1])));
    assert_eq!(get(&s.admin.0).await.0, StatusCode::NOT_FOUND);
    let stranger = s.t.user("suzuha").await;
    assert_eq!(get(&stranger.0).await.0, StatusCode::NOT_FOUND, "не участник");
}

#[tokio::test]
async fn channel_perms_override_server() {
    let s = stage().await;
    let (text2, voice2) = (s.channel("второй", "text", None).await, s.channel("Второй", "voice", None).await);
    let file = s.upload(&s.user.0).await;
    let (theirs1, theirs2) = (s.say(&s.owner.0, s.text, &[]).await.id, s.say(&s.owner.0, text2, &[]).await.id);
    // запрет в одном канале действует только в нём
    set_row(&s.t, Object::Channel(s.text), s.everyone, 0, perm::ATTACH_FILES).await;
    assert_eq!(s.try_say(&s.user.0, s.text, &[file]).await.0, StatusCode::FORBIDDEN);
    s.say(&s.user.0, s.text, &[]).await;
    s.say(&s.user.0, text2, &[file]).await;
    set_row(&s.t, Object::Channel(s.text), s.everyone, 0, perm::SEND_MESSAGES | perm::ADD_REACTIONS).await;
    assert_eq!(s.try_say(&s.user.0, s.text, &[]).await.0, StatusCode::FORBIDDEN);
    s.say(&s.user.0, text2, &[]).await;
    let react = |m: i64| format!("/messages/{m}/reactions/fire");
    assert_eq!(s.status(&s.user.0, Method::PUT, &react(theirs1), None).await, StatusCode::FORBIDDEN, "новый эмодзи");
    assert_eq!(s.status(&s.owner.0, Method::PUT, &react(theirs1), None).await, StatusCode::NO_CONTENT);
    assert_eq!(s.status(&s.user.0, Method::PUT, &react(theirs1), None).await, StatusCode::NO_CONTENT, "уже стоящий — можно");
    assert_eq!(s.status(&s.user.0, Method::PUT, &react(theirs2), None).await, StatusCode::NO_CONTENT);
    set_row(&s.t, Object::Channel(s.voice), s.everyone, 0, perm::CONNECT).await;
    assert_eq!(s.join(&s.user.0, s.voice).await.0, StatusCode::FORBIDDEN);
    assert_eq!(s.join(&s.user.0, voice2).await.0, StatusCode::OK);
    let admins = role_at(&s.t, s.srv, 2).await;
    set_row(&s.t, Object::Channel(s.text), admins, 0, perm::MANAGE_MESSAGES | perm::MANAGE_CHANNELS).await;
    let (m1, m2) = (format!("/messages/{theirs1}"), format!("/messages/{theirs2}"));
    assert_eq!(s.status(&s.admin.0, Method::DELETE, &m1, None).await, StatusCode::FORBIDDEN);
    assert_eq!(s.status(&s.admin.0, Method::DELETE, &m2, None).await, StatusCode::NO_CONTENT);
    let (c1, c2) = (format!("/channels/{}", s.text), format!("/channels/{text2}"));
    let name = || Some(json!({"name": "новое"}));
    assert_eq!(s.status(&s.admin.0, Method::PATCH, &c1, name()).await, StatusCode::FORBIDDEN);
    assert_eq!(s.status(&s.admin.0, Method::DELETE, &c1, None).await, StatusCode::FORBIDDEN);
    assert_eq!(s.status(&s.admin.0, Method::PATCH, &c2, name()).await, StatusCode::OK);

    // на сервере нельзя почти ничего, в одном канале — можно
    set_role_perms(&s.t, s.everyone, perm::VIEW_CHANNEL | perm::READ_HISTORY).await;
    set_row(&s.t, Object::Channel(s.text), s.everyone, 0, 0).await;
    set_row(&s.t, Object::Channel(s.voice), s.everyone, 0, 0).await;
    let me = AccessTarget::User(s.user.1);
    let file = s.upload(&s.user.0).await;
    assert_eq!(s.try_say(&s.user.0, text2, &[]).await.0, StatusCode::FORBIDDEN);
    set_row(&s.t, Object::Channel(s.text), me, perm::SEND_MESSAGES | perm::ATTACH_FILES | perm::MANAGE_MESSAGES | perm::MANAGE_CHANNELS, 0).await;
    set_row(&s.t, Object::Channel(s.voice), me, perm::CONNECT, 0).await;
    let own = s.say(&s.user.0, s.text, &[file]).await.id;
    assert_eq!(s.status(&s.user.0, Method::DELETE, &format!("/messages/{own}"), None).await, StatusCode::NO_CONTENT);
    assert_eq!(s.status(&s.user.0, Method::DELETE, &m1, None).await, StatusCode::NO_CONTENT, "чужое сообщение");
    assert_eq!(s.join(&s.user.0, s.voice).await.0, StatusCode::OK);
    assert_eq!(s.join(&s.user.0, voice2).await.0, StatusCode::FORBIDDEN);
    let (code, v) = s.t.call(Method::PATCH, &c1, Some(&s.user.0), name()).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    let ch: Channel = serde_json::from_value(v).unwrap();
    let want = perm::VIEW_CHANNEL | perm::READ_HISTORY | perm::SEND_MESSAGES | perm::ATTACH_FILES | perm::MANAGE_MESSAGES | perm::MANAGE_CHANNELS;
    assert_eq!((ch.name.as_str(), ch.my_perms, ch.private), ("новое", Some(want), false), "права — самого человека");
    assert_eq!(s.status(&s.user.0, Method::PATCH, &c2, name()).await, StatusCode::FORBIDDEN);
    assert_eq!(s.status(&s.user.0, Method::DELETE, &c1, None).await, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn no_history() {
    let s = stage().await;
    let (old, mine) = (s.upload(&s.owner.0).await, s.upload(&s.user.0).await);
    let theirs = s.say(&s.owner.0, s.text, &[old]).await.id;
    let own = s.say(&s.user.0, s.text, &[mine]).await.id;
    s.say(&s.owner.0, s.text, &[]).await;
    let fire = format!("/messages/{theirs}/reactions/fire");
    let heart = format!("/messages/{theirs}/reactions/heart");
    assert_eq!(s.status(&s.user.0, Method::PUT, &fire, None).await, StatusCode::NO_CONTENT);
    assert_eq!(s.status(&s.owner.0, Method::PUT, &heart, None).await, StatusCode::NO_CONTENT);
    assert_eq!(s.unread(&s.user.0).await, vec![s.text]);

    set_row(&s.t, Object::Channel(s.text), s.everyone, 0, perm::READ_HISTORY).await;
    for q in ["", "?before=1000", "?after=0"] {
        assert!(s.history(&s.user.0, s.text, q).await.is_empty(), "{q}");
        assert_eq!(s.history(&s.owner.0, s.text, q).await.len(), 3, "владелец видит всё: {q}");
    }
    assert!(s.unread(&s.user.0).await.is_empty());
    assert_eq!(s.visible(&s.user.0).await, vec![s.text, s.voice], "сам канал виден");
    assert_eq!(s.status(&s.user.0, Method::GET, &format!("/attachments/{old}"), None).await, StatusCode::NOT_FOUND, "чужое старое");
    assert_eq!(s.status(&s.user.0, Method::GET, &format!("/attachments/{mine}"), None).await, StatusCode::OK, "своё");
    assert_eq!(s.status(&s.user.0, Method::PUT, &format!("/messages/{theirs}/reactions/+1"), None).await, StatusCode::FORBIDDEN, "новая реакция");
    assert_eq!(s.status(&s.user.0, Method::PUT, &heart, None).await, StatusCode::FORBIDDEN, "уже стоящая");
    assert_eq!(s.status(&s.user.0, Method::DELETE, &fire, None).await, StatusCode::NO_CONTENT, "снять свою");
    assert_eq!(s.status(&s.user.0, Method::POST, &format!("/channels/{}/read", s.text), Some(json!({"message_id": theirs}))).await, StatusCode::NO_CONTENT);
    s.say(&s.user.0, s.text, &[]).await;
    assert_eq!(s.status(&s.user.0, Method::DELETE, &format!("/messages/{own}"), None).await, StatusCode::NO_CONTENT, "своё удалить можно");
}

#[tokio::test]
async fn join_sources_use_channel_perms() {
    let s = stage().await;
    let voice2 = s.channel("Второй", "voice", None).await;
    set_row(&s.t, Object::Channel(s.voice), s.everyone, 0, perm::CAMERA | perm::STREAM).await;
    set_row(&s.t, Object::Channel(voice2), AccessTarget::User(s.user.1), 0, perm::SPEAK).await;
    let sources = async |ch| {
        let (code, v) = s.join(&s.user.0, ch).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        grants_of(v).can_publish_sources
    };
    assert_eq!(sources(s.voice).await, ["microphone"]);
    assert_eq!(sources(voice2).await, ["camera", "screen_share", "screen_share_audio"]);
}

#[tokio::test]
async fn webhook_checks_channel_perms() {
    let s = stage().await;
    let voice2 = s.channel("Второй", "voice", None).await;
    let id = s.user.1.to_string();
    for (n, deny) in [perm::VIEW_CHANNEL, perm::CONNECT].into_iter().enumerate() {
        set_row(&s.t, Object::Channel(s.voice), s.everyone, 0, deny).await;
        hook(&s.t, "participant_joined", &s.room(s.voice), &id, "PA_1").await;
        assert_eq!(s.t.removed(), vec![(s.room(s.voice), id.clone()); n + 1]);
        assert!(s.rosters(&s.owner.0).await.is_empty());
    }
    hook(&s.t, "participant_joined", &s.room(voice2), &id, "PA_2").await;
    assert_eq!(s.rosters(&s.owner.0).await, vec![VoiceRoster { channel_id: voice2, user_ids: vec![s.user.1] }]);
    assert_eq!(s.t.removed().len(), 2, "в другом канале право есть");
}

#[tokio::test]
async fn summon_needs_target_access() {
    let s = stage().await;
    assert_eq!(s.summon(&s.owner.0, s.voice, s.user.1).await.0, StatusCode::NO_CONTENT);
    for deny in [perm::VIEW_CHANNEL, perm::CONNECT] {
        set_row(&s.t, Object::Channel(s.voice), AccessTarget::User(s.user.1), 0, deny).await;
        let (code, v) = s.summon(&s.owner.0, s.voice, s.user.1).await;
        assert_eq!((code, err(&v)), (StatusCode::FORBIDDEN, "forbidden".to_string()));
        assert_eq!(v["message"], "У этого человека нет доступа к каналу");
    }
    let stranger = s.t.user("suzuha").await;
    assert_eq!(s.summon(&s.owner.0, s.voice, stranger.1).await.0, StatusCode::NOT_FOUND, "не участник");
    assert_eq!(s.summon(&s.owner.0, s.text, stranger.1).await.0, StatusCode::BAD_REQUEST, "тип канала — раньше проверки цели");
    assert_eq!(s.summon(&s.owner.0, s.voice, s.admin.1).await.0, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn category_visible_through_child() {
    let s = stage().await;
    let cat = s.category("Закрытая").await;
    let ch = s.channel("внутри", "text", Some(cat)).await;
    let hidden = s.channel("тайна", "text", Some(cat)).await;
    set_row(&s.t, Object::Category(cat), s.everyone, 0, perm::VIEW_CHANNEL).await;
    set_row(&s.t, Object::Channel(hidden), s.everyone, 0, perm::VIEW_CHANNEL).await;
    let l = layout(&s.t, &s.user.0, s.srv).await;
    assert_eq!(l.categories.len(), 1);
    assert_eq!((l.categories[0].id, l.categories[0].my_perms, l.categories[0].private), (cat, Some(0), true));
    let inside = l.channels.iter().find(|c| c.id == ch).unwrap();
    assert_eq!((inside.my_perms, inside.private), (Some(perm::EVERYONE_DEFAULT), false));
    assert!(l.channels.iter().all(|c| c.id != hidden));
    set_row(&s.t, Object::Channel(ch), s.everyone, 0, perm::VIEW_CHANNEL).await;
    assert!(layout(&s.t, &s.user.0, s.srv).await.categories.is_empty(), "видимых каналов нет — нет и категории");
    // владельцу видно всё, даже пустая закрытая категория
    let l = layout(&s.t, &s.owner.0, s.srv).await;
    assert_eq!((l.categories.len(), l.channels.len()), (1, 4));
    assert_eq!(l.categories[0].my_perms, Some(perm::ALL));
    assert!(l.channels.iter().find(|c| c.id == ch).unwrap().private);
    // «Видеть канал» в самой категории показывает её и без каналов
    set_row(&s.t, Object::Category(cat), AccessTarget::User(s.user.1), perm::VIEW_CHANNEL, 0).await;
    let l = layout(&s.t, &s.user.0, s.srv).await;
    assert_eq!(l.categories.len(), 1);
    assert_eq!(l.categories[0].my_perms, Some(perm::EVERYONE_DEFAULT));
}

#[tokio::test]
async fn category_rights() {
    let s = stage().await;
    let cat = s.category("Категория").await;
    let visible_by_child = s.category("Закрытая с каналом").await;
    s.channel("внутри", "text", Some(visible_by_child)).await;
    let hidden = s.category("Тайная").await;
    for c in [visible_by_child, hidden] {
        set_row(&s.t, Object::Category(c), s.everyone, 0, perm::VIEW_CHANNEL).await;
    }
    let channels = format!("/servers/{}/channels", s.srv);
    let of = |c: i64| {
        [
            (Method::POST, channels.clone(), Some(json!({"name": "новый", "kind": "text", "category_id": c}))),
            (Method::PATCH, format!("/categories/{c}"), Some(json!({"name": "новая"}))),
            (Method::DELETE, format!("/categories/{c}"), None),
        ]
    };
    // без «Видеть канал» в категории — как будто её нет (роль «Админ» не исключение)
    for tok in [&s.user.0, &s.admin.0] {
        for c in [visible_by_child, hidden] {
            for ((m, uri, body), (_, gone, gone_body)) in of(c).into_iter().zip(of(MISSING)) {
                let (code, v) = s.t.call(m.clone(), &uri, Some(tok), body).await;
                assert_eq!(code, StatusCode::NOT_FOUND, "{m} {uri}: {v}");
                assert_eq!(s.t.call(m, &gone, Some(tok), gone_body).await, (code, v), "{uri}");
            }
        }
    }
    let admins = role_at(&s.t, s.srv, 2).await;
    set_row(&s.t, Object::Category(cat), admins, 0, perm::MANAGE_CHANNELS).await;
    for (m, uri, body) in of(cat) {
        assert_eq!(s.status(&s.admin.0, m.clone(), &uri, body).await, StatusCode::FORBIDDEN, "{m} {uri}");
    }
    // право только в категории: в ней — можно, вне её и новую категорию — нельзя
    set_row(&s.t, Object::Category(cat), AccessTarget::User(s.user.1), perm::MANAGE_CHANNELS, 0).await;
    let outside = || Some(json!({"name": "снаружи", "kind": "text"}));
    assert_eq!(s.status(&s.user.0, Method::POST, &channels, outside()).await, StatusCode::FORBIDDEN);
    assert_eq!(s.status(&s.user.0, Method::POST, "/channels", outside()).await, StatusCode::FORBIDDEN);
    let in_cat = || Some(json!({"name": "снаружи", "kind": "text", "category_id": cat}));
    assert_eq!(s.status(&s.user.0, Method::POST, "/channels", in_cat()).await, StatusCode::FORBIDDEN, "старый запрос — по правам сервера");
    let new_category = format!("/servers/{}/categories", s.srv);
    assert_eq!(s.status(&s.user.0, Method::POST, &new_category, Some(json!({"name": "x"}))).await, StatusCode::FORBIDDEN);
    for ((m, uri, body), want) in of(cat).into_iter().zip([StatusCode::CREATED, StatusCode::OK, StatusCode::NO_CONTENT]) {
        let (code, v) = s.t.call(m, &uri, Some(&s.user.0), body).await;
        assert_eq!(code, want, "{uri}: {v}");
        if want == StatusCode::OK {
            let l: ChannelLayout = serde_json::from_value(v).unwrap();
            assert_eq!(l.categories.iter().map(|c| c.id).collect::<Vec<_>>(), vec![cat, visible_by_child], "в ответе — раскладка автора");
        }
    }
}

#[tokio::test]
async fn admin_role_does_not_see_private() {
    let s = stage().await;
    set_row(&s.t, Object::Channel(s.text), s.everyone, 0, perm::VIEW_CHANNEL).await;
    assert_eq!(s.visible(&s.admin.0).await, vec![s.voice]);
    assert_eq!(s.try_say(&s.admin.0, s.text, &[]).await.0, StatusCode::NOT_FOUND);
    // явное разрешение роли в канале — видно
    set_row(&s.t, Object::Channel(s.text), role_at(&s.t, s.srv, 2).await, perm::VIEW_CHANNEL, 0).await;
    assert_eq!(s.visible(&s.admin.0).await, vec![s.text, s.voice]);
    s.say(&s.admin.0, s.text, &[]).await;
}

#[tokio::test]
async fn owner_and_administrator_see_private() {
    let s = stage().await;
    let moderators = role_at(&s.t, s.srv, 1).await;
    set_role_perms(&s.t, moderators, perm::ADMINISTRATOR).await;
    let boss = s.t.user("kurisu").await;
    s.t.add_member(s.srv, boss.1, 1).await;
    for target in [s.everyone, moderators, AccessTarget::User(s.owner.1), AccessTarget::User(boss.1)] {
        set_row(&s.t, Object::Channel(s.text), target, 0, perm::CATEGORY_BITS).await;
    }
    for tok in [&s.owner.0, &boss.0] {
        let l = layout(&s.t, tok, s.srv).await;
        let ch = l.channels.iter().find(|c| c.id == s.text).unwrap();
        assert_eq!((ch.my_perms, ch.private), (Some(perm::ALL), true));
        s.say(tok, s.text, &[]).await;
    }
    assert_eq!(s.visible(&s.user.0).await, vec![s.voice]);
}

#[tokio::test]
async fn images_never_serve_attachments() {
    let s = stage().await;
    let att = s.upload(&s.owner.0).await;
    let key: String = sqlx::query_scalar("SELECT storage_key FROM attachments WHERE id = ?").bind(att).fetch_one(&s.t.pool).await.unwrap();
    assert!(s.t.uploads.join(&key).exists(), "файл лежит в общей папке с картинками профиля");
    let uri = format!("/images/{key}");
    assert_eq!(s.status(&s.owner.0, Method::GET, &uri, None).await, StatusCode::NOT_FOUND, "неотправленное");
    s.say(&s.owner.0, s.text, &[att]).await;
    for tok in [&s.owner.0, &s.user.0] {
        assert_eq!(s.status(tok, Method::GET, &uri, None).await, StatusCode::NOT_FOUND, "отправленное");
    }
}

#[tokio::test]
async fn layout_event_is_personal() {
    let s = stage().await;
    set_row(&s.t, Object::Channel(s.text), s.everyone, 0, perm::VIEW_CHANNEL).await;
    let mut streams = Vec::new();
    for tok in [&s.owner.0, &s.user.0] {
        let req = Request::builder().uri("/events").header(header::AUTHORIZATION, format!("Bearer {tok}")).body(Body::empty()).unwrap();
        let (mut body, mut buf) = (s.t.app.clone().oneshot(req).await.unwrap().into_body(), String::new());
        assert_eq!(next_event(&mut body, &mut buf).await, ServerEvent::Hello);
        streams.push((body, buf));
    }
    let uri = format!("/channels/{}", s.text);
    assert_eq!(s.status(&s.owner.0, Method::PATCH, &uri, Some(json!({"name": "тайна"}))).await, StatusCode::OK);
    s.channel("общий", "text", None).await;
    for ((body, buf), (tok, perms, names)) in streams.iter_mut().zip([
        (&s.owner.0, perm::ALL, [vec!["тайна", "General"], vec!["тайна", "General", "общий"]]),
        (&s.user.0, perm::EVERYONE_DEFAULT, [vec!["General"], vec!["General", "общий"]]),
    ]) {
        for want in names {
            let mut e = next_event(body, buf).await;
            // между раскладками — составы видимых голосовых каналов (он один)
            while matches!(&e, ServerEvent::Presence { .. }) || matches!(&e, ServerEvent::Voice { roster, .. } if roster.channel_id == s.voice) {
                e = next_event(body, buf).await;
            }
            match e {
                ServerEvent::LayoutChanged { server_id, layout } => {
                    assert_eq!(server_id, s.srv);
                    assert_eq!(layout.channels.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), want);
                    assert!(layout.channels.iter().all(|c| c.my_perms == Some(perms)));
                }
                e => panic!("{e:?}"),
            }
        }
        let l = layout(&s.t, tok, s.srv).await;
        assert!(l.channels.iter().all(|c| c.my_perms == Some(perms)));
    }
}

#[tokio::test]
async fn put_layout_never_moves_hidden() {
    let s = stage().await;
    let text2 = s.channel("второй", "text", None).await;
    let uri = format!("/servers/{}/layout", s.srv);
    let order = |ids: &[i64]| Some(json!({"categories": [], "channels": ids.iter().map(|id| json!({"id": id})).collect::<Vec<_>>()}));
    let positions = async || -> Vec<(i64, i64)> {
        sqlx::query_as("SELECT id, position FROM channels ORDER BY id").fetch_all(&s.t.pool).await.unwrap()
    };
    let before = positions().await;
    set_row(&s.t, Object::Channel(s.text), s.everyone, 0, perm::VIEW_CHANNEL).await;
    let (code, with_missing) = s.t.call(Method::PUT, &uri, Some(&s.admin.0), order(&[text2, s.voice, MISSING])).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    for ids in [&[text2, s.voice, s.text][..], &[text2]] {
        let got = s.t.call(Method::PUT, &uri, Some(&s.admin.0), order(ids)).await;
        assert_eq!(got, (code, with_missing.clone()), "{ids:?}: скрытый id не отличить от несуществующего");
        assert_eq!(positions().await, before);
    }
    let (code, v) = s.t.call(Method::PUT, &uri, Some(&s.owner.0), order(&[text2, s.voice, s.text])).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    let l: ChannelLayout = serde_json::from_value(v).unwrap();
    assert_eq!(l.channels.iter().map(|c| c.id).collect::<Vec<_>>(), vec![text2, s.voice, s.text]);
    assert_eq!(s.visible(&s.admin.0).await, vec![text2, s.voice]);
}

#[tokio::test]
async fn snapshot_details() {
    let s = stage().await;
    let cat = s.category("Категория").await;
    let (ch, c) = (Object::Channel(s.text), Object::Category(cat));
    let me = AccessTarget::User(s.user.1);
    set_row(&s.t, ch, me, perm::VIEW_CHANNEL, perm::SEND_MESSAGES).await;
    set_row(&s.t, ch, s.everyone, 0, perm::VIEW_CHANNEL).await;
    let a = Access::read(&s.t.pool, s.srv).await.unwrap();
    let mut rows = a.rows(ch);
    rows.sort_by_key(|(t, _)| *t == me);
    let ov = |allow, deny| perm::Overwrite { allow, deny };
    assert_eq!(rows, vec![(s.everyone, ov(0, perm::VIEW_CHANNEL)), (me, ov(perm::VIEW_CHANNEL, perm::SEND_MESSAGES))]);
    assert!(a.rows(c).is_empty());
    assert!(a.is_private(ch) && a.private_set(ch) && !a.is_private(c) && !a.private_set(c));
    assert_eq!(a.viewers(s.text), vec![s.owner.1, s.user.1]);
    // неизвестные человек и объект — доступа нет
    let stranger = s.t.user("suzuha").await.1;
    assert!(a.member(stranger).is_none());
    assert_eq!((a.perms(stranger, ch), a.perms(s.owner.1, Object::Channel(MISSING)), a.perms(s.owner.1, Object::Category(MISSING))), (0, 0, 0));
    assert!(a.viewers(MISSING).is_empty());
    assert!(a.is_private(Object::Channel(MISSING)));
    let l = a.layout_for(stranger);
    assert!(l.channels.is_empty() && l.categories.is_empty());
    let m = a.member(s.admin.1).unwrap();
    assert_eq!((m.position, m.is_owner, m.perms), (2, false, perm::ALL & !perm::ADMINISTRATOR), "права сервера, а не канала");
    // строка ушедшего человека доступа не даёт
    sqlx::query("DELETE FROM server_members WHERE user_id = ?").bind(s.user.1).execute(&s.t.pool).await.unwrap();
    let a = Access::read(&s.t.pool, s.srv).await.unwrap();
    assert_eq!((a.perms(s.user.1, ch), a.rows(ch).len()), (0, 2));
    // «Видеть каналы» снято на сервере: замок есть, переключатель выключен
    set_role_perms(&s.t, s.everyone, perm::EVERYONE_DEFAULT & !perm::VIEW_CHANNEL).await;
    let a = Access::read(&s.t.pool, s.srv).await.unwrap();
    assert!(a.is_private(c) && !a.private_set(c));
    assert!(Access::read(&s.t.pool, MISSING).await.is_err());
    // связь с категорией видна в раскладке
    sqlx::query("UPDATE channels SET perms_synced = 1 WHERE id = ?").bind(s.voice).execute(&s.t.pool).await.unwrap();
    let synced: Vec<bool> = layout(&s.t, &s.owner.0, s.srv).await.channels.iter().map(|c| c.synced).collect();
    assert_eq!(synced, vec![false, true]);
}

// ---------------------------------------------------------------- пересчёт доступа и вложения «вживую»

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64
}

#[tokio::test]
async fn live_attachment_without_history() {
    let s = stage().await;
    let reader = s.t.user("kurisu").await;
    s.t.add_member(s.srv, reader.1, 0).await;
    let text = Object::Channel(s.text);
    let status = async |tok: &str, att: i64| s.status(tok, Method::GET, &format!("/attachments/{att}"), None).await;
    let send = async || {
        let att = s.upload(&s.owner.0).await;
        (s.say(&s.owner.0, s.text, &[att]).await.id, att)
    };
    set_row(&s.t, text, s.everyone, 0, perm::READ_HISTORY).await;
    set_row(&s.t, text, AccessTarget::User(reader.1), perm::READ_HISTORY, 0).await;
    let (_, old) = send().await;

    let mut user = Stream::open(&s.t, &s.user.0).await;
    let mut with_history = Stream::open(&s.t, &reader.0).await;
    let (mid, live) = send().await;
    let (mid2, live2) = send().await;
    user.message(mid2).await;
    with_history.message(mid2).await;
    assert_eq!(status(&s.user.0, live).await, StatusCode::OK, "пришло вживую");
    assert_eq!(status(&s.user.0, live2).await, StatusCode::OK);
    assert_eq!(status(&s.user.0, old).await, StatusCode::NOT_FOUND, "отправлено до открытия потока");
    assert_eq!(status(&s.admin.0, live).await, StatusCode::NOT_FOUND, "не в сети при отправке");
    assert!(s.history(&s.user.0, s.text, "").await.is_empty(), "история по-прежнему закрыта");
    // с правом читать историю пара не нужна и не запоминается
    assert_eq!(status(&reader.0, live).await, StatusCode::OK);
    set_row(&s.t, text, AccessTarget::User(reader.1), 0, 0).await;
    assert_eq!(status(&reader.0, live).await, StatusCode::NOT_FOUND);
    // удалённое сообщение теряет пару, остальные остаются
    assert_eq!(s.status(&s.owner.0, Method::DELETE, &format!("/messages/{mid}"), None).await, StatusCode::NO_CONTENT);
    assert!(!s.t.state.inner.live_grants.allows(s.user.1, mid, 0));
    assert_eq!(status(&s.user.0, live).await, StatusCode::NOT_FOUND);
    // чужая правка доступа пару не трогает
    backend::access::changed(&s.t.state, s.srv).await;
    assert_eq!(status(&s.user.0, live2).await, StatusCode::OK);

    let me = AccessTarget::User(s.user.1);
    set_row(&s.t, text, me, 0, perm::VIEW_CHANNEL).await;
    assert_eq!(status(&s.user.0, live2).await, StatusCode::NOT_FOUND, "пары мало: канал не виден, даже если пересчёта ещё не было");
    backend::access::changed(&s.t.state, s.srv).await;
    // получателей посчитали до потери доступа, а пару записали после пересчёта: её уберёт следующий пересчёт
    s.t.state.inner.live_grants.add(s.user.1, s.text, mid2, unix_now());
    assert_eq!(status(&s.user.0, live2).await, StatusCode::NOT_FOUND);
    backend::access::changed(&s.t.state, s.srv).await;
    set_row(&s.t, text, me, 0, 0).await;
    backend::access::changed(&s.t.state, s.srv).await;
    assert_eq!(status(&s.user.0, live2).await, StatusCode::NOT_FOUND, "вернувшийся доступ пару не возвращает");
}

#[tokio::test]
async fn grants_gone_with_channel_server_and_on_failure() {
    let s = stage().await;
    let g = &s.t.state.inner.live_grants;
    let extra = s.channel("второй", "text", None).await;
    let has = |m: i64| g.allows(s.user.1, m, 0);
    for (ch, m) in [(s.text, 901), (extra, 902)] {
        g.add(s.user.1, ch, m, 0);
    }
    assert_eq!(s.status(&s.owner.0, Method::DELETE, &format!("/channels/{extra}"), None).await, StatusCode::NO_CONTENT);
    assert!(has(901) && !has(902));
    assert_eq!(s.status(&s.owner.0, Method::DELETE, &format!("/servers/{}", s.srv), None).await, StatusCode::NO_CONTENT);
    assert!(!has(901));

    let s = stage().await;
    let g = &s.t.state.inner.live_grants;
    g.add(s.user.1, s.text, 903, 0);
    sqlx::query("DROP TABLE channel_overwrites").execute(&s.t.pool).await.unwrap();
    backend::access::changed(&s.t.state, s.srv).await;
    assert!(!g.allows(s.user.1, 903, 0), "неизвестно, кто видит канал, — пары не остаются");
}

#[tokio::test]
async fn role_change_grants_access_immediately() {
    let s = stage().await;
    let (admins, moders) = (role_at(&s.t, s.srv, 2).await, role_at(&s.t, s.srv, 1).await);
    let (AccessTarget::Role(admin_id), AccessTarget::Role(moder_id)) = (admins, moders) else { panic!() };
    set_row(&s.t, Object::Channel(s.text), s.everyone, 0, perm::VIEW_CHANNEL).await;
    set_row(&s.t, Object::Channel(s.text), moders, perm::VIEW_CHANNEL, 0).await;
    let mut stream = Stream::open(&s.t, &s.admin.0).await;
    let uri = format!("/servers/{}/members/{}/roles", s.srv, s.admin.1);
    for (ids, want) in [(vec![admin_id, moder_id], vec![s.text, s.voice]), (vec![admin_id], vec![s.voice])] {
        let (code, v) = s.t.call(Method::PUT, &uri, Some(&s.admin.0), Some(json!({"role_ids": ids}))).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        let got = loop {
            if let ServerEvent::LayoutChanged { layout, .. } = stream.next().await {
                break layout.channels.iter().map(|c| c.id).collect::<Vec<_>>();
            }
        };
        assert_eq!(got, want);
        assert_eq!(s.visible(&s.admin.0).await, want);
    }
}

#[tokio::test]
async fn corrupt_masks_close_access() {
    // испорченная маска роли: -1 как набор бит означала бы «все права»
    for position in [0, 1] {
        let s = stage().await;
        let moder = s.t.user("kurisu").await;
        s.t.add_member(s.srv, moder.1, 1).await;
        let AccessTarget::Role(role) = role_at(&s.t, s.srv, position).await else { panic!() };
        sqlx::query("UPDATE server_roles SET permissions = -1 WHERE id = ?").bind(role).execute(&s.t.pool).await.unwrap();
        assert!(Access::read(&s.t.pool, s.srv).await.is_err(), "позиция {position}");
        let history = format!("/channels/{}/messages", s.text);
        assert_eq!(s.status(&moder.0, Method::GET, &history, None).await, StatusCode::INTERNAL_SERVER_ERROR);
        // права сервера (perm::member)
        let invites = format!("/servers/{}/invites", s.srv);
        assert_eq!(s.status(&moder.0, Method::GET, &invites, None).await, StatusCode::INTERNAL_SERVER_ERROR);
    }
    let s = stage().await;
    sqlx::query("INSERT INTO channel_overwrites (channel_id, user_id, allow, deny) VALUES (?, ?, -1, 0)")
        .bind(s.text)
        .bind(s.user.1)
        .execute(&s.t.pool)
        .await
        .unwrap();
    assert!(Access::read(&s.t.pool, s.srv).await.is_err());
    assert_eq!(s.try_say(&s.user.0, s.text, &[]).await.0, StatusCode::INTERNAL_SERVER_ERROR);
}

/// Испорченная маска роли не превращается во «все права» ни в списке ролей, ни при их правке и выдаче.
#[tokio::test]
async fn corrupt_role_mask_is_error_in_role_requests() {
    let s = stage().await;
    let AccessTarget::Role(role) = role_at(&s.t, s.srv, 1).await else { panic!() };
    sqlx::query("UPDATE server_roles SET permissions = -1 WHERE id = ?").bind(role).execute(&s.t.pool).await.unwrap();
    let roles = format!("/servers/{}/roles", s.srv);
    let one = format!("{roles}/{role}");
    let give = format!("/servers/{}/members/{}/roles", s.srv, s.user.1);
    for (m, uri, body) in [
        (Method::GET, &roles, None),
        (Method::PATCH, &one, Some(json!({"name": "новое"}))),
        (Method::DELETE, &one, None),
    ] {
        assert_eq!(s.status(&s.owner.0, m.clone(), uri, body).await, StatusCode::INTERNAL_SERVER_ERROR, "{m} {uri}");
    }
    let body = Some(json!({"role_ids": [role]}));
    assert_eq!(s.status(&s.admin.0, Method::PUT, &give, body).await, StatusCode::INTERNAL_SERVER_ERROR);
    let name: String = sqlx::query_scalar("SELECT name FROM server_roles WHERE id = ?").bind(role).fetch_one(&s.t.pool).await.unwrap();
    assert_eq!(name, "Модератор", "ничего не записано");
}

// ---------------------------------------------------------------- уход людей и удаление ролей

#[tokio::test]
async fn leave_kick_ban_clear_allow_keep_deny() {
    let s = stage().await;
    let cat = s.category("Закрытая").await;
    ok_info(s.private(&s.owner.0, Object::Category(cat), true).await);
    let linked = s.channel("внутри", "text", Some(cat)).await;
    let (category, linked, text, voice) = (Object::Category(cat), Object::Channel(linked), Object::Channel(s.text), Object::Channel(s.voice));
    ok_info(s.private(&s.owner.0, text, true).await);
    let (view, send) = (perm::VIEW_CHANNEL, perm::SEND_MESSAGES);
    // другой сервер, где есть тот же человек
    let other = s.t.create_server(&s.owner.0, "Другой").await.id;
    let elsewhere = Object::Channel(layout(&s.t, &s.owner.0, other).await.channels[0].id);
    let admin = AccessTarget::User(s.admin.1);
    set_row(&s.t, text, admin, view, send).await;
    let members = format!("/servers/{}/members", s.srv);
    let bans = format!("/servers/{}/bans", s.srv);
    for (name, how) in [("kurisu", "выход"), ("moeka", "кик"), ("suzuha", "бан")] {
        let u = s.t.user(name).await;
        let me = AccessTarget::User(u.1);
        s.t.add_member(s.srv, u.1, 0).await;
        s.t.add_member(other, u.1, 0).await;
        let before = s.dump().await;
        set_row(&s.t, elsewhere, me, send, 0).await;
        ok_info(s.patch(&s.owner.0, category, me, [view, send, 0]).await);
        set_row(&s.t, text, me, view, 0).await;
        set_row(&s.t, voice, me, perm::SPEAK, perm::CONNECT).await;
        assert!(s.visible(&u.0).await.contains(&s.text), "{how}");
        let code = match how {
            "выход" => s.status(&u.0, Method::DELETE, &format!("{members}/@me"), None).await,
            "кик" => s.status(&s.owner.0, Method::DELETE, &format!("{members}/{}", u.1), None).await,
            _ => s.status(&s.owner.0, Method::POST, &bans, Some(json!({"user_id": u.1}))).await,
        };
        assert_eq!(code, StatusCode::NO_CONTENT, "{how}");
        assert_eq!(s.row(category, me).await, Some((0, send)), "{how}: категория");
        assert_eq!(s.row(text, me).await, None, "{how}: пустая строка удалена");
        assert_eq!(s.row(voice, me).await, Some((0, perm::CONNECT)), "{how}: канал");
        let copy = s.access(linked).await;
        assert!(copy.synced, "{how}");
        assert_eq!(copy.overwrites, s.access(category).await.overwrites, "{how}: связанная копия та же");
        assert_eq!(s.row(elsewhere, me).await, Some((send, 0)), "{how}: другой сервер не тронут");
        assert_eq!(s.row(text, admin).await, Some((view, send)), "{how}: чужие строки не тронуты");
        // вернулся: прежнего личного доступа нет, запреты действуют
        if how == "бан" {
            assert_eq!(s.status(&s.owner.0, Method::DELETE, &format!("{bans}/{}", u.1), None).await, StatusCode::NO_CONTENT);
        }
        s.t.add_member(s.srv, u.1, 0).await;
        assert_eq!(s.visible(&u.0).await, vec![s.voice], "{how}");
        assert_eq!(s.join(&u.0, s.voice).await.0, StatusCode::FORBIDDEN, "{how}");
        // убрать свои строки перед следующим заходом
        sqlx::query("DELETE FROM channel_overwrites WHERE user_id = ?").bind(u.1).execute(&s.t.pool).await.unwrap();
        sqlx::query("DELETE FROM category_overwrites WHERE user_id = ?").bind(u.1).execute(&s.t.pool).await.unwrap();
        assert_eq!(s.dump().await, before, "{how}");
    }
}

#[tokio::test]
async fn role_delete_removes_rows() {
    let s = stage().await;
    let low = s.low_role("Низ").await;
    let cat = s.category("Категория").await;
    let inside = s.channel("внутри", "text", Some(cat)).await;
    let objects = [Object::Category(cat), Object::Channel(inside), Object::Channel(s.voice)];
    for obj in objects {
        set_row(&s.t, obj, s.everyone, 0, perm::ADD_REACTIONS).await;
    }
    let before = s.dump().await;
    for obj in objects {
        set_row(&s.t, obj, low, perm::VIEW_CHANNEL, perm::MANAGE_CHANNELS).await;
    }
    let AccessTarget::Role(id) = low else { panic!() };
    assert_eq!(s.status(&s.owner.0, Method::DELETE, &format!("/servers/{}/roles/{id}", s.srv), None).await, StatusCode::NO_CONTENT);
    assert_eq!(s.dump().await, before);
}

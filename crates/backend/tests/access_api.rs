//! Правка прав каналов и категорий (роли, этап 2): запросы `access`, `private` и «Синхронизировать».

mod common;

use axum::http::{Method, StatusCode};
use backend::access::Object;
use common::*;
use proto::{AccessTarget, ChannelKind, ServerEvent, perm};
use serde_json::{Value, json};

/// Все запросы прав объекта (у канала — ещё и «Синхронизировать»).
fn access_requests(obj: Object) -> Vec<(Method, String, Option<Value>)> {
    let row = row_uri(obj, AccessTarget::Role(1));
    let mut v = vec![
        (Method::GET, format!("{}/access", base(obj)), None),
        (Method::PATCH, row.clone(), bits(0, perm::SEND_MESSAGES, 0)),
        (Method::DELETE, row, None),
        (Method::PUT, format!("{}/private", base(obj)), Some(json!({"private": true}))),
    ];
    if let Object::Channel(_) = obj {
        v.push((Method::POST, format!("{}/access/sync", base(obj)), None));
    }
    v
}

#[tokio::test]
async fn access_lists_rows_in_order() {
    let s = stage().await;
    let ch = Object::Channel(s.text);
    let (admins, moders) = (role_at(&s.t, s.srv, 2).await, role_at(&s.t, s.srv, 1).await);
    let gone = s.t.user("Amane").await;
    let targets = [AccessTarget::User(s.user.1), s.everyone, AccessTarget::User(gone.1), moders, AccessTarget::User(s.admin.1), admins];
    for t in targets {
        set_row(&s.t, ch, t, perm::SEND_MESSAGES, perm::ATTACH_FILES).await;
    }
    sqlx::query("UPDATE users SET display_name = 'Bob' WHERE id = ?").bind(s.user.1).execute(&s.t.pool).await.unwrap();
    let info = s.access(ch).await;
    assert_eq!((info.private, info.private_set, info.synced), (false, false, false));
    let got: Vec<_> = info.overwrites.iter().map(|o| (o.target, o.user.as_ref().map(|u| u.shown_name()))).collect();
    let want = [
        (admins, None),
        (moders, None),
        (s.everyone, None),
        (AccessTarget::User(gone.1), Some("Amane")),
        (AccessTarget::User(s.user.1), Some("Bob")),
        (AccessTarget::User(s.admin.1), Some("daru")),
    ];
    assert_eq!(got, want, "роли сверху вниз, @everyone, затем люди по имени (и не участник)");
    assert!(info.overwrites.iter().all(|o| (o.allow, o.deny) == (perm::SEND_MESSAGES, perm::ATTACH_FILES)));
}

#[tokio::test]
async fn patch_changes_only_named_bits() {
    let s = stage().await;
    let (ch, me) = (Object::Channel(s.text), AccessTarget::User(s.user.1));
    let (send, files, react) = (perm::SEND_MESSAGES, perm::ATTACH_FILES, perm::ADD_REACTIONS);
    for (masks, want) in [
        ([0, send | files, 0], Some((0, send | files))),
        ([react, 0, 0], Some((react, send | files))),
        ([files, 0, 0], Some((react | files, send))),
        ([0, react, send], Some((files, react))),
        ([0, 0, 0], Some((files, react))),
        ([0, 0, files | react | send], None),
        ([0, 0, 0], None),
    ] {
        let info = ok_info(s.patch(&s.owner.0, ch, s.everyone, masks).await);
        let row = info.overwrites.iter().find(|o| o.target == s.everyone).map(|o| (o.allow, o.deny));
        assert_eq!(row, want, "{masks:?}");
        assert_eq!(s.access(ch).await, info, "в ответе — новое состояние");
    }
    assert!(s.dump().await.0.is_empty(), "пустая строка удалена");
    // биты другого типа канала (копия из категории) PATCH не трогает
    set_row(&s.t, ch, me, perm::CONNECT, perm::SPEAK).await;
    ok_info(s.patch(&s.owner.0, ch, me, [send, 0, 0]).await);
    assert_eq!(s.row(ch, me).await, Some((perm::CONNECT | send, perm::SPEAK)));
    ok_info(s.patch(&s.owner.0, ch, me, [0, 0, send]).await);
    assert_eq!(s.row(ch, me).await, Some((perm::CONNECT, perm::SPEAK)));
    // DELETE убирает строку целиком, повторный — ничего не меняет
    for _ in 0..2 {
        assert!(ok_info(s.del(&s.owner.0, ch, me).await).overwrites.is_empty());
    }
}

/// Правки разных битов одной строки не затирают друг друга, а чужая запись посреди правки не мешает ей.
#[tokio::test]
async fn concurrent_patches_keep_both_bits() {
    let mut d = setup_on_disk().await;
    let owner = d.t.user("okabe").await;
    let srv = d.t.create_server(&owner.0, "Лаб").await;
    let ch = layout(&d.t, &owner.0, srv.id).await.channels.iter().find(|c| c.kind == ChannelKind::Text).unwrap().id;
    let everyone = AccessTarget::Role(srv.roles.iter().find(|r| r.is_everyone).unwrap().id);
    let uri = row_uri(Object::Channel(ch), everyone);
    for _ in 0..10 {
        let patch = |masks: [u32; 3]| d.t.call(Method::PATCH, &uri, Some(&owner.0), bits(masks[0], masks[1], masks[2]));
        let (a, b) = tokio::join!(patch([perm::SEND_MESSAGES, 0, 0]), patch([0, perm::ADD_REACTIONS, 0]));
        assert_eq!((a.0, b.0), (StatusCode::OK, StatusCode::OK), "{} {}", a.1, b.1);
        let rows: Vec<(i64, i64)> = sqlx::query_as("SELECT allow, deny FROM channel_overwrites").fetch_all(&d.t.pool).await.unwrap();
        assert_eq!(rows, vec![(i64::from(perm::SEND_MESSAGES), i64::from(perm::ADD_REACTIONS))]);
        let cleared = patch([0, 0, perm::SEND_MESSAGES | perm::ADD_REACTIONS]).await;
        assert_eq!(cleared.0, StatusCode::OK, "{}", cleared.1);
    }
    let body = json!({"deny": perm::SEND_MESSAGES});
    let (code, v) = d.call_with_conflicts(Method::PATCH, &uri, &owner.0, body).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    d.close().await;
}

#[tokio::test]
async fn invalid_requests_422() {
    let s = stage().await;
    let cat = s.category("Категория").await;
    let (text, voice, category) = (Object::Channel(s.text), Object::Channel(s.voice), Object::Category(cat));
    let stranger = s.t.user("suzuha").await;
    let foreign = s.t.create_server(&stranger.0, "Чужой").await.roles[0].id;
    let gone = AccessTarget::User(s.t.user("kurisu").await.1);
    set_row(&s.t, text, gone, 0, perm::SEND_MESSAGES).await;
    set_row(&s.t, text, s.everyone, 0, perm::SEND_MESSAGES).await;
    let before = s.dump().await;
    let send = perm::SEND_MESSAGES;
    for (what, obj, target, masks) in [
        ("ADMINISTRATOR", text, s.everyone, [perm::ADMINISTRATOR, 0, 0]),
        ("ADMINISTRATOR в категории", category, s.everyone, [0, perm::ADMINISTRATOR, 0]),
        ("право сервера", category, s.everyone, [0, 0, perm::KICK]),
        ("неизвестный бит", category, s.everyone, [1 << 31, 0, 0]),
        ("голос в текстовом", text, s.everyone, [perm::CONNECT, 0, 0]),
        ("сброс голоса в текстовом", text, s.everyone, [0, 0, perm::CONNECT]),
        ("текст в голосовом", voice, s.everyone, [0, perm::READ_HISTORY, 0]),
        ("allow и deny", text, s.everyone, [send, send, 0]),
        ("allow и clear", text, s.everyone, [send, 0, send]),
        ("deny и clear", text, s.everyone, [0, send, send]),
        ("роль другого сервера", text, AccessTarget::Role(foreign), [send, 0, 0]),
        ("нет такой роли", text, AccessTarget::Role(MISSING), [0, 0, 0]),
        ("новый не участник", text, AccessTarget::User(stranger.1), [0, send, 0]),
        ("не участник без изменений", text, AccessTarget::User(stranger.1), [0, 0, 0]),
        ("нет такого человека", text, AccessTarget::User(MISSING), [send, 0, 0]),
        ("новый allow ушедшему", text, gone, [send, 0, 0]),
        ("у ушедшего нет строки в этом канале", voice, gone, [0, perm::CONNECT, 0]),
    ] {
        assert_invalid(s.patch(&s.owner.0, obj, target, masks).await, what);
    }
    for (what, target) in [("@everyone", s.everyone), ("чужая роль", AccessTarget::Role(foreign)), ("не участник", AccessTarget::User(stranger.1))] {
        assert_invalid(s.del(&s.owner.0, text, target).await, what);
    }
    assert_invalid(s.sync(&s.owner.0, s.text).await, "канал без категории");
    let unknown = format!("{}/access/group/1", base(text));
    assert_eq!(s.status(&s.owner.0, Method::DELETE, &unknown, None).await, StatusCode::NOT_FOUND, "нет такого вида цели");
    assert_eq!(s.dump().await, before);
    // запрет ушедшего можно изменить и убрать
    ok_info(s.patch(&s.owner.0, text, gone, [0, perm::ADD_REACTIONS, send]).await);
    assert_eq!(s.row(text, gone).await, Some((0, perm::ADD_REACTIONS)));
    ok_info(s.del(&s.owner.0, text, gone).await);

    // лимит строк
    for i in 0..100 {
        let id = sqlx::query("INSERT INTO server_roles (server_id, name, position, permissions, is_default) VALUES (?, 'r', ?, 0, 0)")
            .bind(s.srv)
            .bind(100 + i)
            .execute(&s.t.pool)
            .await
            .unwrap()
            .last_insert_rowid();
        set_row(&s.t, voice, AccessTarget::Role(id), perm::SPEAK, 0).await;
    }
    let before = s.dump().await;
    let me = AccessTarget::User(s.user.1);
    assert_invalid(s.patch(&s.owner.0, voice, me, [perm::SPEAK, 0, 0]).await, "101-я строка");
    assert_invalid(s.private(&s.owner.0, voice, true).await, "101-я строка — @everyone");
    assert_eq!(s.dump().await, before);
    let last = role_at(&s.t, s.srv, 199).await;
    ok_info(s.patch(&s.owner.0, voice, last, [0, perm::SPEAK, 0]).await);
    ok_info(s.del(&s.owner.0, voice, last).await);
    let before = s.dump().await;
    assert_invalid(s.private(&s.admin.0, voice, true).await, "@everyone — сотая, личная строка автора — 101-я");
    assert_eq!(s.dump().await, before);
    assert_eq!(ok_info(s.patch(&s.owner.0, voice, me, [perm::SPEAK, 0, 0]).await).overwrites.len(), 100);
}

#[tokio::test]
async fn cannot_escalate_by_any_route() {
    let s = stage().await;
    // позиции: 1 — низшая роль, 2 — модератор, 3 — админ; модератор управляет правами, но многого не может сам
    let low = s.low_role("Низ").await;
    let (moders, admins) = (role_at(&s.t, s.srv, 2).await, role_at(&s.t, s.srv, 3).await);
    set_role_perms(&s.t, moders, perm::MANAGE_ROLES).await;
    let moder = s.t.user("kurisu").await;
    s.t.add_member(s.srv, moder.1, 2).await;
    let equal = s.t.user("moeka").await;
    s.t.add_member(s.srv, equal.1, 2).await;
    let no_roles = s.t.user("suzuha").await;
    s.t.add_member(s.srv, no_roles.1, 0).await;
    let cat = s.category("Категория").await;
    let inside = s.channel("внутри", "text", Some(cat)).await;
    let person = |u: &(String, i64)| AccessTarget::User(u.1);
    let (send, manage) = (perm::SEND_MESSAGES, perm::MANAGE_ROLES);
    for obj in [Object::Channel(inside), Object::Category(cat)] {
        set_row(&s.t, obj, admins, send, 0).await;
        set_row(&s.t, obj, low, perm::MANAGE_CHANNELS, 0).await;
        set_row(&s.t, obj, person(&s.user), 0, perm::MANAGE_MESSAGES).await;
        set_row(&s.t, obj, person(&moder), perm::READ_HISTORY, perm::ADD_REACTIONS).await;
        set_row(&s.t, obj, person(&no_roles), manage, 0).await;
        set_row(&s.t, obj, person(&equal), 0, send).await;
        let before = s.dump().await;
        for (what, target, masks) in [
            ("разрешить то, чего нет", low, [perm::MANAGE_MESSAGES, 0, 0]),
            ("запретить то, чего нет", low, [0, perm::MANAGE_MESSAGES, 0]),
            ("сбросить чужой бит", low, [0, 0, perm::MANAGE_CHANNELS]),
            ("снять чужой запрет", person(&s.user), [0, 0, perm::MANAGE_MESSAGES]),
            ("чужой бит вместе со своим", s.everyone, [send, perm::MANAGE_MESSAGES, 0]),
            ("дать право управлять правами", low, [manage, 0, 0]),
            ("отнять право управлять правами", person(&no_roles), [0, 0, manage]),
            ("своя роль", moders, [0, send, 0]),
            ("роль выше", admins, [0, 0, send]),
            ("человек на своей позиции", person(&equal), [0, 0, send]),
            ("человек выше", person(&s.admin), [0, send, 0]),
            ("владелец", person(&s.owner), [0, send, 0]),
            ("свой allow", person(&moder), [send, 0, 0]),
            ("свой deny", person(&moder), [0, send, 0]),
            ("снять свой deny", person(&moder), [0, 0, perm::ADD_REACTIONS]),
        ] {
            let (code, v) = s.patch(&moder.0, obj, target, masks).await;
            assert_eq!((code, err(&v)), (StatusCode::FORBIDDEN, "forbidden".to_string()), "{what}: {v}");
        }
        for (what, target) in [
            ("чужой бит", low),
            ("чужой запрет", person(&s.user)),
            ("роль выше", admins),
            ("равный", person(&equal)),
            ("MANAGE_ROLES", person(&no_roles)),
            ("своя строка с deny", person(&moder)),
        ] {
            let (code, v) = s.del(&moder.0, obj, target).await;
            assert_eq!(code, StatusCode::FORBIDDEN, "DELETE, {what}: {v}");
        }
        // управляющий правами без единой роли не трогает @everyone
        let (code, v) = s.private(&no_roles.0, obj, true).await;
        assert_eq!(code, StatusCode::FORBIDDEN, "{v}");
        assert_eq!(s.patch(&no_roles.0, obj, s.everyone, [0, send, 0]).await.0, StatusCode::FORBIDDEN);
        assert_eq!(s.dump().await, before);
    }
    // «Синхронизировать»: строка категории, которую автору нельзя добавить, изменить или удалить в канале
    let (ch, category) = (Object::Channel(inside), Object::Category(cat));
    for (target, in_channel, in_category) in [
        (low, (perm::MANAGE_CHANNELS, 0), (perm::MANAGE_CHANNELS | manage, 0)),
        (low, (perm::MANAGE_CHANNELS, 0), (0, 0)),
        (admins, (send, 0), (0, send)),
        (person(&equal), (0, send), (0, 0)),
        (person(&moder), (perm::READ_HISTORY, perm::ADD_REACTIONS), (perm::READ_HISTORY | send, perm::ADD_REACTIONS)),
        (person(&moder), (perm::READ_HISTORY, perm::ADD_REACTIONS), (perm::READ_HISTORY, 0)),
        (moders, (0, 0), (send, 0)),
    ] {
        set_row(&s.t, category, target, in_category.0, in_category.1).await;
        let before = s.dump().await;
        let (code, v) = s.sync(&moder.0, inside).await;
        assert_eq!(code, StatusCode::FORBIDDEN, "{target:?} {in_category:?}: {v}");
        assert_eq!(s.dump().await, before);
        set_row(&s.t, category, target, in_channel.0, in_channel.1).await;
    }
    // бит другого типа канала, которого нет у автора
    set_role_perms(&s.t, s.everyone, perm::EVERYONE_DEFAULT & !perm::CONNECT).await;
    set_row(&s.t, ch, low, perm::MANAGE_CHANNELS | perm::CONNECT, 0).await;
    let before = s.dump().await;
    assert_eq!(s.sync(&moder.0, inside).await.0, StatusCode::FORBIDDEN);
    assert_eq!(s.dump().await, before);
    set_row(&s.t, ch, low, perm::CONNECT, 0).await;
    assert_eq!(s.del(&moder.0, ch, low).await.0, StatusCode::FORBIDDEN);
    set_row(&s.t, ch, low, 0, 0).await;
    // а разрешённое — можно
    ok_info(s.patch(&moder.0, ch, low, [0, send, 0]).await);
    ok_info(s.patch(&moder.0, ch, s.everyone, [0, perm::ATTACH_FILES, 0]).await);
    ok_info(s.del(&moder.0, ch, low).await);
}

#[tokio::test]
async fn sync_is_all_or_nothing() {
    let s = stage().await;
    let low = s.low_role("Низ").await;
    let admins = role_at(&s.t, s.srv, 3).await;
    let cat = s.category("Категория").await;
    let ch = s.channel("внутри", "text", Some(cat)).await;
    s.link(ch, false).await;
    set_row(&s.t, Object::Channel(ch), AccessTarget::User(s.user.1), perm::SEND_MESSAGES, 0).await;
    set_row(&s.t, Object::Category(cat), low, 0, perm::SEND_MESSAGES).await;
    set_row(&s.t, Object::Category(cat), admins, 0, perm::SEND_MESSAGES).await;
    let before = s.dump().await;
    assert_eq!(s.sync(&s.admin.0, ch).await.0, StatusCode::FORBIDDEN, "одну из строк нельзя");
    assert_eq!(s.dump().await, before, "ни одна не изменилась");
    set_row(&s.t, Object::Category(cat), admins, 0, 0).await;
    let info = ok_info(s.sync(&s.admin.0, ch).await);
    assert!(info.synced);
    assert_eq!(s.row(Object::Channel(ch), low).await, Some((0, perm::SEND_MESSAGES)));
    assert_eq!(s.row(Object::Channel(ch), AccessTarget::User(s.user.1)).await, None);
}

#[tokio::test]
async fn private_is_explicit() {
    let s = stage().await;
    let cat = s.category("Категория").await;
    let inside = s.channel("внутри", "text", Some(cat)).await;
    let me = AccessTarget::User(s.user.1);
    set_role_perms(&s.t, s.everyone, perm::EVERYONE_DEFAULT & !perm::VIEW_CHANNEL).await;
    for obj in [Object::Channel(inside), Object::Category(cat)] {
        set_row(&s.t, obj, me, perm::SEND_MESSAGES, perm::ADD_REACTIONS).await;
        let state = async || {
            let i = s.access(obj).await;
            (i.private, i.private_set)
        };
        assert_eq!(state().await, (true, false), "скрыт правами сервера");
        let info = ok_info(s.private(&s.owner.0, obj, true).await);
        assert_eq!((info.private, info.private_set), (true, true));
        assert_eq!(s.row(obj, s.everyone).await, Some((0, perm::VIEW_CHANNEL)));
        set_role_perms(&s.t, s.everyone, perm::EVERYONE_DEFAULT).await;
        assert_eq!(state().await, (true, true), "право вернули на сервере — канал закрыт");
        set_role_perms(&s.t, s.everyone, perm::EVERYONE_DEFAULT & !perm::VIEW_CHANNEL).await;
        // выключение только убирает запрет
        let info = ok_info(s.private(&s.owner.0, obj, false).await);
        assert_eq!((info.private, info.private_set), (true, false));
        assert_eq!(s.row(obj, s.everyone).await, None, "allow не ставится");
        // включение снимает allow, остальные биты и строки не трогает
        set_row(&s.t, obj, s.everyone, perm::VIEW_CHANNEL | perm::READ_HISTORY, perm::SEND_MESSAGES).await;
        assert_eq!(state().await, (false, false));
        ok_info(s.private(&s.owner.0, obj, true).await);
        assert_eq!(s.row(obj, s.everyone).await, Some((perm::READ_HISTORY, perm::VIEW_CHANNEL | perm::SEND_MESSAGES)));
        ok_info(s.private(&s.owner.0, obj, false).await);
        assert_eq!(s.row(obj, s.everyone).await, Some((perm::READ_HISTORY, perm::SEND_MESSAGES)));
        assert_eq!(s.row(obj, me).await, Some((perm::SEND_MESSAGES, perm::ADD_REACTIONS)));
    }
    // повтор ничего не меняет, связь не снимает и раскладку не рассылает
    for on in [false, true] {
        ok_info(s.private(&s.owner.0, Object::Channel(inside), on).await);
        s.link(inside, true).await;
        let before = s.dump().await;
        let mut stream = Stream::open(&s.t, &s.owner.0).await;
        assert!(ok_info(s.private(&s.owner.0, Object::Channel(inside), on).await).synced);
        ok_info(s.patch(&s.owner.0, Object::Channel(inside), s.everyone, [0, 0, 0]).await);
        assert_eq!(s.dump().await, before);
        let name = format!("новое-{on}");
        assert_eq!(s.status(&s.owner.0, Method::PATCH, &format!("/channels/{inside}"), Some(json!({"name": name}))).await, StatusCode::OK);
        let layout = loop {
            if let ServerEvent::LayoutChanged { layout, .. } = stream.next().await {
                break layout;
            }
        };
        assert!(layout.channels.iter().any(|c| c.name == name), "первая раскладка — уже после переименования");
    }
}

#[tokio::test]
async fn private_adds_author() {
    let s = stage().await;
    let cat = s.category("Категория").await;
    let (text, voice, category) = (Object::Channel(s.text), Object::Channel(s.voice), Object::Category(cat));
    let author = AccessTarget::User(s.admin.1);
    let (view, connect) = (perm::VIEW_CHANNEL, perm::CONNECT);
    for (obj, want) in [(text, view), (voice, view | connect), (category, view | connect)] {
        let info = ok_info(s.private(&s.admin.0, obj, true).await);
        assert!(info.private && info.private_set);
        assert_eq!(s.row(obj, author).await, Some((want, 0)), "{obj:?}");
        assert_eq!(s.access(obj).await.overwrites.len(), 2, "только @everyone и автор");
        // строка остаётся и после открытия
        ok_info(s.private(&s.admin.0, obj, false).await);
        assert_eq!(s.row(obj, author).await, Some((want, 0)), "{obj:?}");
        assert_eq!(s.row(obj, s.everyone).await, None);
        ok_info(s.del(&s.admin.0, obj, author).await);
    }
    // права, которых у автора не было, не добавляются; его запреты остаются
    for (target, deny) in [(author, connect), (s.everyone, connect)] {
        set_role_perms(&s.t, role_at(&s.t, s.srv, 2).await, perm::MANAGE_ROLES).await;
        set_row(&s.t, voice, target, 0, deny).await;
        ok_info(s.private(&s.admin.0, voice, true).await);
        assert_eq!(s.row(voice, author).await, Some((view, if target == author { connect } else { 0 })));
        for t in [author, s.everyone] {
            set_row(&s.t, voice, t, 0, 0).await;
        }
    }
    // доступ через роль — личная строка не нужна; владельцу — тоже
    let admins = role_at(&s.t, s.srv, 2).await;
    set_row(&s.t, text, admins, view, 0).await;
    ok_info(s.private(&s.admin.0, text, true).await);
    assert_eq!(s.row(text, author).await, None);
    ok_info(s.private(&s.owner.0, voice, true).await);
    assert_eq!(s.row(voice, AccessTarget::User(s.owner.1)).await, None);
}

#[tokio::test]
async fn author_can_remove_own_row_if_role_gives_access() {
    let s = stage().await;
    let ch = Object::Channel(s.voice);
    let (author, admins) = (AccessTarget::User(s.admin.1), role_at(&s.t, s.srv, 2).await);
    ok_info(s.private(&s.admin.0, ch, true).await);
    assert_lockout(s.del(&s.admin.0, ch, author).await, "доступ только личный");
    assert_lockout(s.patch(&s.admin.0, ch, author, [0, 0, perm::VIEW_CHANNEL]).await, "и по одному биту");
    ok_info(s.patch(&s.owner.0, ch, admins, [perm::VIEW_CHANNEL, 0, 0]).await);
    ok_info(s.patch(&s.admin.0, ch, author, [0, 0, perm::VIEW_CHANNEL]).await);
    assert_eq!(s.row(ch, author).await, Some((perm::CONNECT, 0)));
    ok_info(s.del(&s.admin.0, ch, author).await);
    assert_eq!(s.row(ch, author).await, None);
}

#[tokio::test]
async fn cannot_lock_self_out() {
    let s = stage().await;
    let (view, send) = (perm::VIEW_CHANNEL, perm::SEND_MESSAGES);
    let moders = role_at(&s.t, s.srv, 1).await;
    let AccessTarget::Role(moder_id) = moders else { panic!() };
    sqlx::query("INSERT INTO server_member_roles (server_id, user_id, role_id) VALUES (?, ?, ?)")
        .bind(s.srv)
        .bind(s.admin.1)
        .bind(moder_id)
        .execute(&s.t.pool)
        .await
        .unwrap();
    let cat = s.category("Категория").await;
    let inside = s.channel("внутри", "text", Some(cat)).await;
    s.link(inside, true).await;
    for obj in [Object::Channel(s.text), Object::Category(cat)] {
        let before = s.dump().await;
        assert_lockout(s.patch(&s.admin.0, obj, s.everyone, [0, view, 0]).await, "@everyone");
        assert_lockout(s.patch(&s.admin.0, obj, moders, [0, view, 0]).await, "своя нижняя роль");
        assert_eq!(s.dump().await, before);
        // доступ держится на нижней роли
        set_row(&s.t, obj, s.everyone, 0, view).await;
        set_row(&s.t, obj, moders, view | send, 0).await;
        let before = s.dump().await;
        assert_lockout(s.patch(&s.admin.0, obj, moders, [0, 0, view]).await, "сброс разрешения");
        assert_lockout(s.del(&s.admin.0, obj, moders).await, "DELETE");
        assert_eq!(s.dump().await, before);
    }
    // в категории автор виден через нижнюю роль, а синхронизация скрыла бы канал
    set_row(&s.t, Object::Category(cat), moders, 0, 0).await;
    s.link(inside, false).await;
    let before = s.dump().await;
    assert_lockout(s.sync(&s.admin.0, inside).await, "sync");
    assert_eq!(s.dump().await, before);
    // владельца и ADMINISTRATOR это не касается
    ok_info(s.sync(&s.owner.0, inside).await);
    set_role_perms(&s.t, moders, perm::ADMINISTRATOR).await;
    ok_info(s.patch(&s.admin.0, Object::Channel(s.text), moders, [0, view, 0]).await);
    ok_info(s.patch(&s.admin.0, Object::Channel(s.text), AccessTarget::User(s.admin.1), [0, view | perm::MANAGE_ROLES, 0]).await);
}

#[tokio::test]
async fn category_edit_updates_synced_only() {
    let s = stage().await;
    let cat = s.category("Категория").await;
    let other = s.category("Другая").await;
    let open = s.channel("связан", "text", Some(cat)).await;
    let hidden = s.channel("скрыт", "voice", Some(cat)).await;
    let own = s.channel("отдельный", "text", Some(cat)).await;
    let elsewhere = s.channel("в другой", "text", Some(other)).await;
    for (ch, on) in [(open, true), (hidden, true), (own, false), (elsewhere, true)] {
        s.link(ch, on).await;
    }
    let me = AccessTarget::User(s.user.1);
    set_row(&s.t, Object::Channel(hidden), s.everyone, 0, perm::VIEW_CHANNEL).await;
    set_row(&s.t, Object::Channel(own), me, perm::SEND_MESSAGES, 0).await;
    assert!(!s.visible(&s.admin.0).await.contains(&hidden));
    let untouched = [(own, s.access(Object::Channel(own)).await), (elsewhere, s.access(Object::Channel(elsewhere)).await)];
    let check = async |what: &str| {
        let want = s.access(Object::Category(cat)).await;
        assert!(!want.synced, "у категории связи нет");
        for ch in [open, hidden] {
            let got = s.access(Object::Channel(ch)).await;
            assert!(got.synced, "{what}: связь осталась");
            assert_eq!(got.overwrites, want.overwrites, "{what}");
        }
        for (ch, before) in &untouched {
            assert_eq!(&s.access(Object::Channel(*ch)).await, before, "{what}: несвязанный");
        }
    };
    let category = Object::Category(cat);
    ok_info(s.patch(&s.admin.0, category, me, [perm::CONNECT, perm::SEND_MESSAGES, 0]).await);
    check("PATCH").await;
    assert_eq!(s.row(Object::Channel(open), me).await, Some((perm::CONNECT, perm::SEND_MESSAGES)), "и биты другого типа канала");
    ok_info(s.private(&s.admin.0, category, true).await);
    check("private").await;
    assert!(s.access(Object::Channel(hidden)).await.private_set);
    assert!(s.visible(&s.admin.0).await.contains(&hidden), "у связанного канала теперь те же права, что у категории");
    assert!(!s.visible(&s.user.0).await.contains(&open));
    ok_info(s.del(&s.admin.0, category, me).await);
    check("DELETE").await;
}

#[tokio::test]
async fn channel_edit_unsyncs() {
    let s = stage().await;
    let cat = s.category("Категория").await;
    let ch = s.channel("внутри", "text", Some(cat)).await;
    let (obj, me) = (Object::Channel(ch), AccessTarget::User(s.user.1));
    for o in [obj, Object::Category(cat)] {
        set_row(&s.t, o, me, perm::SEND_MESSAGES, 0).await;
    }
    s.link(ch, true).await;
    // ничего не изменилось — связь на месте
    assert!(ok_info(s.patch(&s.owner.0, obj, me, [perm::SEND_MESSAGES, 0, perm::ATTACH_FILES]).await).synced);
    assert!(ok_info(s.del(&s.owner.0, obj, AccessTarget::User(s.admin.1)).await).synced);
    assert!(ok_info(s.private(&s.owner.0, obj, false).await).synced);
    let category = s.access(Object::Category(cat)).await;
    assert!(!ok_info(s.patch(&s.owner.0, obj, me, [0, perm::SEND_MESSAGES, 0]).await).synced, "PATCH");
    // вернули те же права — связь сама не восстановилась
    assert!(!ok_info(s.patch(&s.owner.0, obj, me, [perm::SEND_MESSAGES, 0, 0]).await).synced);
    s.link(ch, true).await;
    assert!(!ok_info(s.private(&s.owner.0, obj, true).await).synced, "private");
    s.link(ch, true).await;
    assert!(!ok_info(s.del(&s.owner.0, obj, me).await).synced, "DELETE");
    assert_eq!(s.access(Object::Category(cat)).await, category, "категория не меняется");
}

#[tokio::test]
async fn sync_copies_and_links() {
    let s = stage().await;
    let cat = s.category("Категория").await;
    let ch = s.channel("внутри", "text", Some(cat)).await;
    let (obj, category) = (Object::Channel(ch), Object::Category(cat));
    let (me, author) = (AccessTarget::User(s.user.1), AccessTarget::User(s.admin.1));
    let gone = AccessTarget::User(s.t.user("kurisu").await.1);
    s.link(ch, false).await;
    set_row(&s.t, category, me, perm::CONNECT, perm::SEND_MESSAGES).await;
    set_row(&s.t, category, gone, 0, perm::VIEW_CHANNEL).await;
    set_row(&s.t, obj, s.everyone, perm::ATTACH_FILES, 0).await;
    set_row(&s.t, obj, author, perm::SEND_MESSAGES, 0).await;
    let info = ok_info(s.sync(&s.admin.0, ch).await);
    assert!(info.synced);
    assert_eq!(info.overwrites, s.access(category).await.overwrites, "все строки — из категории, в том числе запрет ушедшего");
    assert_eq!(info.overwrites.len(), 2);
    // повтор ничего не меняет
    let before = s.dump().await;
    assert!(ok_info(s.sync(&s.admin.0, ch).await).synced);
    assert_eq!(s.dump().await, before);
    // права совпадают, но канал не связан — связывается
    s.link(ch, false).await;
    assert!(ok_info(s.sync(&s.admin.0, ch).await).synced);
    assert_eq!(s.dump().await, before);
    // теперь канал меняется вместе с категорией; видеть категорию для синхронизации не нужно
    ok_info(s.patch(&s.owner.0, category, me, [0, 0, perm::SEND_MESSAGES]).await);
    assert_eq!(s.row(obj, me).await, Some((perm::CONNECT, 0)));
    set_row(&s.t, category, author, 0, perm::VIEW_CHANNEL).await;
    s.link(ch, false).await;
    assert_eq!(s.sync(&s.admin.0, ch).await.0, StatusCode::FORBIDDEN, "свой запрет из категории");
    set_row(&s.t, category, author, 0, 0).await;
    set_row(&s.t, category, s.everyone, 0, perm::VIEW_CHANNEL).await;
    set_row(&s.t, obj, s.everyone, 0, perm::VIEW_CHANNEL).await;
    set_row(&s.t, obj, role_at(&s.t, s.srv, 2).await, perm::VIEW_CHANNEL, 0).await;
    set_row(&s.t, category, role_at(&s.t, s.srv, 2).await, perm::VIEW_CHANNEL, 0).await;
    assert!(ok_info(s.sync(&s.admin.0, ch).await).synced);
}

#[tokio::test]
async fn access_hidden_404_and_no_right_403() {
    let s = stage().await;
    let cat = s.category("Категория").await;
    let child = s.channel("внутри", "text", Some(cat)).await;
    let stranger = s.t.user("suzuha").await;
    let objects = [Object::Channel(child), Object::Channel(s.voice), Object::Category(cat)];
    for obj in objects {
        for (m, uri, body) in access_requests(obj) {
            let (code, v) = s.t.call(m.clone(), &uri, Some(&s.user.0), body.clone()).await;
            assert_eq!((code, err(&v)), (StatusCode::FORBIDDEN, "forbidden".to_string()), "{m} {uri}: {v}");
            assert_eq!(s.status(&stranger.0, m.clone(), &uri, body).await, StatusCode::NOT_FOUND, "не участник: {m} {uri}");
        }
        let (code, _) = s.patch(&s.user.0, obj, s.everyone, [perm::ADMINISTRATOR, 0, 0]).await;
        assert_eq!(code, StatusCode::FORBIDDEN, "право проверяется раньше запроса");
        let (code, v) = s.patch(&s.admin.0, obj, AccessTarget::User(s.owner.1), [perm::ADMINISTRATOR, 0, 0]).await;
        assert_invalid((code, v), "запрос проверяется раньше правил");
    }
    // право управлять правами — только в одном канале
    set_row(&s.t, Object::Channel(child), AccessTarget::User(s.user.1), perm::MANAGE_ROLES, 0).await;
    for (obj, want) in objects.into_iter().zip([StatusCode::OK, StatusCode::FORBIDDEN, StatusCode::FORBIDDEN]) {
        assert_eq!(s.status(&s.user.0, Method::GET, &format!("{}/access", base(obj)), None).await, want, "{obj:?}");
    }
    // а у «Админа» его в одном канале нет
    set_row(&s.t, Object::Channel(s.voice), role_at(&s.t, s.srv, 2).await, 0, perm::MANAGE_ROLES).await;
    for (m, uri, body) in access_requests(Object::Channel(s.voice)) {
        assert_eq!(s.status(&s.admin.0, m.clone(), &uri, body).await, StatusCode::FORBIDDEN, "{m} {uri}");
    }
    // категория видна только из-за канала внутри — для её прав она не существует
    set_row(&s.t, Object::Category(cat), s.everyone, 0, perm::VIEW_CHANNEL).await;
    set_row(&s.t, Object::Channel(s.voice), s.everyone, 0, perm::VIEW_CHANNEL).await;
    assert_eq!(layout(&s.t, &s.admin.0, s.srv).await.categories.len(), 1);
    let before = s.dump().await;
    for (obj, missing) in [(Object::Category(cat), Object::Category(MISSING)), (Object::Channel(s.voice), Object::Channel(MISSING))] {
        for ((m, uri, body), (_, gone, _)) in access_requests(obj).into_iter().zip(access_requests(missing)) {
            for tok in [&s.admin.0, &s.user.0] {
                let (code, v) = s.t.call(m.clone(), &uri, Some(tok), body.clone()).await;
                assert_eq!((code, err(&v)), (StatusCode::NOT_FOUND, "not_found".to_string()), "{m} {uri}: {v}");
                assert_eq!(s.t.call(m.clone(), &gone, Some(tok), body.clone()).await, (code, v), "{gone}");
            }
        }
    }
    assert_eq!(s.dump().await, before);
}

/// Неверный запрос (422) важнее запрета (403), в каком бы порядке ни лежали строки.
#[tokio::test]
async fn sync_checks_departed_first() {
    let s = stage().await;
    let admins = role_at(&s.t, s.srv, 2).await;
    let gone = AccessTarget::User(s.t.user("kurisu").await.1);
    for admins_first in [true, false] {
        let cat = s.category("Категория").await;
        let ch = s.channel("внутри", "text", Some(cat)).await;
        s.link(ch, false).await;
        let rows = [(admins, 0, perm::SEND_MESSAGES), (gone, perm::VIEW_CHANNEL, 0)];
        for i in if admins_first { [0, 1] } else { [1, 0] } {
            set_row(&s.t, Object::Category(cat), rows[i].0, rows[i].1, rows[i].2).await;
        }
        let before = s.dump().await;
        for tok in [&s.admin.0, &s.owner.0] {
            assert_invalid(s.sync(tok, ch).await, "новый allow ушедшему");
            assert_eq!(s.dump().await, before);
        }
    }
}

/// Правка записана, и сразу после этого автор ушёл с сервера: ответ — успех и состояние на момент записи.
#[tokio::test]
async fn saved_edit_never_returns_error() {
    let mut d = setup_on_disk().await;
    let owner = d.t.user("okabe").await;
    let author = d.t.user("daru").await;
    let srv = d.t.create_server(&owner.0, "Лаб").await;
    d.t.add_member(srv.id, author.1, 2).await;
    let ch = layout(&d.t, &owner.0, srv.id).await.channels[0].id;
    let everyone = AccessTarget::Role(srv.roles.iter().find(|r| r.is_everyone).unwrap().id);
    let uri = row_uri(Object::Channel(ch), everyone);
    let leave = "DELETE FROM server_members WHERE user_id <> (SELECT owner_id FROM servers) AND EXISTS (SELECT 1 FROM channel_overwrites)";
    let answer = d.call_with_writes(Method::PATCH, &uri, &author.0, json!({"deny": perm::SEND_MESSAGES}), leave).await;
    let info = ok_info(answer);
    assert_eq!(info.overwrites.iter().map(|o| (o.target, o.deny)).collect::<Vec<_>>(), vec![(everyone, perm::SEND_MESSAGES)]);
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM server_members").fetch_one(&d.t.pool).await.unwrap();
    assert_eq!(left, 1, "автор ушёл до ответа");
    d.close().await;
}

/// Своя нижняя роль — обычная цель: дать ей можно только то, что есть у самого автора.
#[tokio::test]
async fn own_lower_role_gets_no_foreign_bits() {
    let s = stage().await;
    let low = s.low_role("Низ").await;
    let moders = role_at(&s.t, s.srv, 2).await;
    set_role_perms(&s.t, moders, perm::MANAGE_ROLES).await;
    let moder = s.t.user("kurisu").await;
    s.t.add_member(s.srv, moder.1, 2).await;
    let AccessTarget::Role(low_id) = low else { panic!() };
    sqlx::query("INSERT INTO server_member_roles (server_id, user_id, role_id) VALUES (?, ?, ?)")
        .bind(s.srv)
        .bind(moder.1)
        .bind(low_id)
        .execute(&s.t.pool)
        .await
        .unwrap();
    let cat = s.category("Категория").await;
    for obj in [Object::Channel(s.text), Object::Category(cat)] {
        let before = s.dump().await;
        for bit in [perm::MANAGE_MESSAGES, perm::MANAGE_CHANNELS, perm::MANAGE_ROLES] {
            let (code, v) = s.patch(&moder.0, obj, low, [bit, 0, 0]).await;
            assert_eq!((code, err(&v)), (StatusCode::FORBIDDEN, "forbidden".to_string()), "{bit}: {v}");
        }
        assert_eq!(s.dump().await, before);
        ok_info(s.patch(&moder.0, obj, low, [perm::SEND_MESSAGES, 0, 0]).await);
    }
}

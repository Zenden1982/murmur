//! Адресная рассылка `GET /events`: события только участникам своих серверов (фаза 9.1).

mod common;

use std::time::Duration;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use backend::{
    access::{self, Object},
    events::{Audience, publish},
    voice,
};
use common::*;
use http_body_util::BodyExt;
use proto::{AccessTarget, ChannelLayout, ServerEvent, VoiceRoster, perm};
use serde_json::json;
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
    /// Следующее событие, кроме «в сети / не в сети».
    async fn next_data(&mut self) -> ServerEvent {
        loop {
            let e = self.next().await;
            if !matches!(e, ServerEvent::Presence { .. }) {
                return e;
            }
        }
    }
    /// Всё, что уже отправлено этому человеку: метка ставится в очередь последней.
    async fn drain(&mut self, t: &T, me: i64) -> Vec<ServerEvent> {
        publish(&t.state, Audience::User(me), ServerEvent::FriendsChanged);
        let mut out = Vec::new();
        loop {
            match self.next_data().await {
                ServerEvent::FriendsChanged => return out,
                e => out.push(e),
            }
        }
    }
}

const RECHECK: Duration = Duration::from_millis(50);

async fn logout_all(t: &T, tok: &str) {
    assert_eq!(t.call(Method::POST, "/auth/logout-all", Some(tok), None).await.0, StatusCode::NO_CONTENT);
}

/// Срок проверки подошёл, пока событий не было: первое же событие завершённому сеансу не уходит.
#[tokio::test]
async fn ended_session_gets_no_overdue_event() {
    let t = setup_with_recheck(RECHECK).await;
    let (a, id) = t.user("okabe").await;
    let mut s = Stream::open(&t, &a).await;
    logout_all(&t, &a).await;
    tokio::time::sleep(RECHECK * 2).await;
    publish(&t.state, Audience::User(id), ServerEvent::FriendsChanged);
    let frame = tokio::time::timeout(Duration::from_secs(5), s.body.frame()).await.expect("поток не закрылся");
    assert!(frame.is_none(), "событие ушло после завершения сеанса");
}

/// События идут чаще периода проверки: живой сеанс их получает, а завершённый всё равно закрывается.
#[tokio::test]
async fn busy_stream_closes_after_session_end() {
    let t = setup_with_recheck(RECHECK).await;
    let (a, id) = t.user("okabe").await;
    let mut s = Stream::open(&t, &a).await;
    let state = t.state.clone();
    let busy = tokio::spawn(async move {
        loop {
            publish(&state, Audience::User(id), ServerEvent::FriendsChanged);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let alive = tokio::time::Instant::now();
    while alive.elapsed() < RECHECK * 6 {
        s.next_data().await;
    }
    logout_all(&t, &a).await;
    tokio::time::timeout(Duration::from_secs(5), async { while s.body.frame().await.is_some() {} })
        .await
        .expect("поток не закрылся");
    busy.abort();
}

async fn text_channel(t: &T, tok: &str, server: i64) -> i64 {
    let (_, v) = t.call(Method::GET, &format!("/servers/{server}/channels"), Some(tok), None).await;
    let l: ChannelLayout = serde_json::from_value(v).unwrap();
    l.channels.iter().find(|c| c.kind == proto::ChannelKind::Text).unwrap().id
}

async fn layout(t: &T, tok: &str, server: i64) -> ChannelLayout {
    let (s, v) = t.call(Method::GET, &format!("/servers/{server}/channels"), Some(tok), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

fn roster(server_id: i64, channel_id: i64, ids: &[i64]) -> ServerEvent {
    ServerEvent::Voice { server_id, roster: VoiceRoster { channel_id, user_ids: ids.to_vec() } }
}

async fn say(t: &T, tok: &str, ch: i64, text: &str) {
    let (s, v) = t.call(Method::POST, &format!("/channels/{ch}/messages"), Some(tok), Some(json!({"content": text}))).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
}

fn text_of(e: ServerEvent) -> String {
    match e {
        ServerEvent::MessageCreated { message } => message.content,
        e => panic!("ожидали сообщение, пришло {e:?}"),
    }
}

#[tokio::test]
async fn events_only_for_member_servers() {
    let t = setup().await;
    let a = t.user("okabe").await;
    let b = t.user("suzuha").await;
    let sa = t.create_server(&a.0, "A").await;
    let sb = t.create_server(&b.0, "B").await;
    let (ca, cb) = (text_channel(&t, &a.0, sa.id).await, text_channel(&t, &b.0, sb.id).await);
    let mut s = Stream::open(&t, &a.0).await;
    say(&t, &b.0, cb, "секрет B").await;
    say(&t, &a.0, ca, "своё").await;
    assert_eq!(text_of(s.next().await), "своё", "сообщение чужого сервера не пришло");
}

#[tokio::test]
async fn joined_server_starts_receiving() {
    let t = setup().await;
    let a = t.user("okabe").await;
    let g = t.user("mayuri").await;
    let sa = t.create_server(&a.0, "A").await;
    let ca = text_channel(&t, &a.0, sa.id).await;
    let mut s = Stream::open(&t, &g.0).await;
    let (_, v) = t.call(Method::POST, &format!("/servers/{}/invites", sa.id), Some(&a.0), Some(json!({}))).await;
    let code = v["code"].as_str().unwrap().to_string();
    t.call(Method::POST, &format!("/invites/{code}/join"), Some(&g.0), None).await;
    match s.next().await {
        ServerEvent::ServerUpserted { server } => assert_eq!(server.id, sa.id),
        e => panic!("{e:?}"),
    }
    match s.next().await {
        ServerEvent::MemberUpserted { server_id, member } => assert_eq!((server_id, member.user.id), (sa.id, g.1)),
        e => panic!("{e:?}"),
    }
    // затем — его раскладка и составы голосовых каналов
    let l = layout(&t, &g.0, sa.id).await;
    assert_eq!(s.next_data().await, ServerEvent::LayoutChanged { server_id: sa.id, layout: l.clone() });
    let voice = l.channels.iter().find(|c| c.kind == proto::ChannelKind::Voice).unwrap().id;
    assert_eq!(s.next_data().await, roster(sa.id, voice, &[]));
    say(&t, &a.0, ca, "привет").await;
    assert_eq!(text_of(s.next_data().await), "привет");
}

#[tokio::test]
async fn kicked_stops_receiving() {
    let t = setup().await;
    let a = t.user("okabe").await;
    let g = t.user("mayuri").await;
    let sa = t.create_server(&a.0, "A").await;
    let ca = text_channel(&t, &a.0, sa.id).await;
    t.add_member(sa.id, g.1, 0).await;
    let mut s = Stream::open(&t, &g.0).await;
    t.call(Method::DELETE, &format!("/servers/{}/members/{}", sa.id, g.1), Some(&a.0), None).await;
    assert_eq!(s.next().await, ServerEvent::ServerRemoved { server_id: sa.id });
    say(&t, &a.0, ca, "после кика").await;
    // событие, адресованное ему самому, — должно прийти раньше (и вместо) сообщения
    let own = t.create_server(&g.0, "Своё").await;
    match s.next().await {
        ServerEvent::ServerUpserted { server } => assert_eq!(server.id, own.id),
        e => panic!("кикнутому пришло {e:?}"),
    }
}

#[tokio::test]
async fn layout_events() {
    let t = setup().await;
    let a = t.user("okabe").await;
    let g = t.user("mayuri").await;
    let sa = t.create_server(&a.0, "A").await;
    t.add_member(sa.id, g.1, 0).await;
    let mut s = Stream::open(&t, &g.0).await;
    t.call(Method::POST, &format!("/servers/{}/channels", sa.id), Some(&a.0), Some(json!({"name": "новый", "kind": "text"}))).await;
    match s.next().await {
        ServerEvent::LayoutChanged { server_id, layout } => {
            assert_eq!(server_id, sa.id);
            assert!(layout.channels.iter().any(|c| c.name == "новый"));
        }
        e => panic!("{e:?}"),
    }
}

#[tokio::test]
async fn old_client_events_shape() {
    let t = setup().await;
    let a = t.user("okabe").await;
    let sa = t.create_server(&a.0, "A").await;
    let ca = text_channel(&t, &a.0, sa.id).await;
    let req = Request::builder().uri("/events").header(header::AUTHORIZATION, format!("Bearer {}", a.0)).body(Body::empty()).unwrap();
    let mut body = t.app.clone().oneshot(req).await.unwrap().into_body();
    let mut buf = String::new();
    next_event(&mut body, &mut buf).await;
    say(&t, &a.0, ca, "x").await;
    // сырой JSON: старый клиент 0.2.x читает type/message/{id,channel_id,author{id,name},content,created_at}
    while !buf.contains("message_created") {
        let f = body.frame().await.unwrap().unwrap();
        if let Ok(d) = f.into_data() {
            buf.push_str(std::str::from_utf8(&d).unwrap());
        }
    }
    let line = buf.lines().find(|l| l.contains("message_created")).unwrap();
    let v: serde_json::Value = serde_json::from_str(line.trim_start_matches("data:").trim()).unwrap();
    assert_eq!(v["type"], "message_created");
    for k in ["id", "channel_id", "content", "created_at"] {
        assert!(!v["message"][k].is_null(), "{k}");
    }
    assert_eq!(v["message"]["author"]["name"], "okabe");
}

#[tokio::test]
async fn streams_per_user_are_capped() {
    let t = setup().await;
    let a = t.user("okabe").await;
    let mut open = Vec::new();
    for _ in 0..8 {
        open.push(Stream::open(&t, &a.0).await);
    }
    let req = Request::builder().uri("/events").header(header::AUTHORIZATION, format!("Bearer {}", a.0)).body(Body::empty()).unwrap();
    assert_eq!(t.app.clone().oneshot(req).await.unwrap().status(), StatusCode::TOO_MANY_REQUESTS);
    // закрыли один — можно снова
    drop(open.pop());
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let _again = Stream::open(&t, &a.0).await;
}

// ---------------------------------------------------------------- доступ к каналам (роли, этап 2)

/// Сервер с владельцем, допущенным и посторонним. Закрыты текстовый «тайна» и голосовой «секретный голос»,
/// открыты созданные вместе с сервером «general» и «General».
struct Lab {
    t: T,
    srv: i64,
    owner: (String, i64),
    viewer: (String, i64),
    outsider: (String, i64),
    everyone: AccessTarget,
    open_text: i64,
    open_voice: i64,
    text: i64,
    voice: i64,
}

impl Lab {
    fn room(&self) -> String {
        voice::room_name(self.srv, self.voice)
    }

    /// Открыть или закрыть оба закрытых канала человеку — прямо в базе, без пересчёта.
    async fn allow(&self, user: i64, on: bool) {
        for ch in [self.text, self.voice] {
            set_row(&self.t, Object::Channel(ch), AccessTarget::User(user), if on { perm::VIEW_CHANNEL } else { 0 }, 0).await;
        }
    }

    async fn new_channel(&self, name: &str, kind: &str) -> i64 {
        let body = json!({"name": name, "kind": kind});
        let (s, v) = self.t.call(Method::POST, &format!("/servers/{}/channels", self.srv), Some(&self.owner.0), Some(body)).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        v["id"].as_i64().unwrap()
    }

    async fn invite(&self) -> String {
        let (s, v) = self.t.call(Method::POST, &format!("/servers/{}/invites", self.srv), Some(&self.owner.0), Some(json!({}))).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        v["code"].as_str().unwrap().to_string()
    }
}

async fn lab() -> Lab {
    let t = setup().await;
    let (owner, viewer, outsider) = (t.user("okabe").await, t.user("kurisu").await, t.user("mayuri").await);
    let srv = t.create_server(&owner.0, "Лаб").await;
    for u in [viewer.1, outsider.1] {
        t.add_member(srv.id, u, 0).await;
    }
    let everyone = AccessTarget::Role(srv.roles.iter().find(|r| r.is_everyone).unwrap().id);
    let l = layout(&t, &owner.0, srv.id).await;
    let of = |k| l.channels.iter().find(|c| c.kind == k).unwrap().id;
    let (open_text, open_voice) = (of(proto::ChannelKind::Text), of(proto::ChannelKind::Voice));
    let mut lab = Lab { t, srv: srv.id, owner, viewer, outsider, everyone, open_text, open_voice, text: 0, voice: 0 };
    lab.text = lab.new_channel("тайна", "text").await;
    lab.voice = lab.new_channel("секретный голос", "voice").await;
    for ch in [lab.text, lab.voice] {
        set_row(&lab.t, Object::Channel(ch), everyone, 0, perm::VIEW_CHANNEL).await;
    }
    lab.allow(lab.viewer.1, true).await;
    lab
}

#[tokio::test]
async fn private_channel_events_reach_only_viewers() {
    let s = lab().await;
    let mut viewer = Stream::open(&s.t, &s.viewer.0).await;
    let mut outsider = Stream::open(&s.t, &s.outsider.0).await;
    let call = async |m: Method, uri: String| {
        assert_eq!(s.t.call(m, &uri, Some(&s.owner.0), None).await.0, StatusCode::NO_CONTENT, "{uri}");
    };
    say(&s.t, &s.owner.0, s.text, "секрет").await;
    let mid = match viewer.next_data().await {
        ServerEvent::MessageCreated { message } => message.id,
        e => panic!("{e:?}"),
    };
    call(Method::PUT, format!("/messages/{mid}/reactions/fire")).await;
    assert!(matches!(viewer.next_data().await, ServerEvent::ReactionsChanged { message_id, .. } if message_id == mid));
    call(Method::DELETE, format!("/messages/{mid}")).await;
    assert_eq!(viewer.next_data().await, ServerEvent::MessageDeleted { channel_id: s.text, message_id: mid });
    hook(&s.t, "participant_joined", &s.room(), &s.owner.1.to_string(), "PA_1").await;
    assert_eq!(viewer.next_data().await, roster(s.srv, s.voice, &[s.owner.1]));
    hook(&s.t, "room_finished", &s.room(), "", "").await;
    assert_eq!(viewer.next_data().await, roster(s.srv, s.voice, &[]));
    // состав открытого канала и сообщение в нём приходят обоим, постороннему — первыми
    hook(&s.t, "participant_joined", &voice::room_name(s.srv, s.open_voice), &s.owner.1.to_string(), "PA_2").await;
    for stream in [&mut viewer, &mut outsider] {
        assert_eq!(stream.next_data().await, roster(s.srv, s.open_voice, &[s.owner.1]));
    }
    say(&s.t, &s.owner.0, s.open_text, "всем").await;
    for stream in [&mut viewer, &mut outsider] {
        assert_eq!(text_of(stream.next_data().await), "всем");
    }
}

#[tokio::test]
async fn recipients_counted_at_send() {
    let s = lab().await;
    let mut viewer = Stream::open(&s.t, &s.viewer.0).await;
    say(&s.t, &s.owner.0, s.text, "первое").await;
    s.allow(s.viewer.1, false).await;
    say(&s.t, &s.owner.0, s.text, "второе").await;
    say(&s.t, &s.owner.0, s.open_text, "всем").await;
    assert_eq!(text_of(viewer.next_data().await), "первое");
    assert_eq!(text_of(viewer.next_data().await), "всем", "второе сообщение уже не для него");
}

#[tokio::test]
async fn audience_failure_sends_only_resync() {
    let s = lab().await;
    let stranger = s.t.user("suzuha").await;
    let mut streams = Vec::new();
    for u in [&s.owner, &s.viewer, &s.outsider, &stranger] {
        streams.push((Stream::open(&s.t, &u.0).await, u.1));
    }
    let event = |ch: i64| ServerEvent::MessageDeleted { channel_id: ch, message_id: 5 };
    // канал успели удалить — это не ошибка
    access::publish_channel(&s.t.state, 999_999, event(999_999)).await;
    for (stream, id) in &mut streams {
        assert_eq!(stream.drain(&s.t, *id).await, vec![]);
    }
    sqlx::query("DROP TABLE channel_overwrites").execute(&s.t.pool).await.unwrap();
    access::publish_channel(&s.t.state, 999_999, event(999_999)).await;
    access::publish_channel(&s.t.state, s.text, event(s.text)).await;
    access::changed(&s.t.state, s.srv).await;
    // владельцу и участникам — по одному Resync на сбой, чужому — ничего
    for (stream, id) in &mut streams {
        let want = if *id == stranger.1 { vec![] } else { vec![ServerEvent::Resync, ServerEvent::Resync] };
        assert_eq!(stream.drain(&s.t, *id).await, want);
    }
    // состав голоса — так же
    voice::joined(&s.t.state, &s.room(), s.owner.1, "PA_1");
    for (stream, id) in streams.iter_mut().filter(|(_, id)| *id != stranger.1) {
        assert_eq!(stream.next_data().await, ServerEvent::Resync, "человек {id}");
    }
}

#[tokio::test]
async fn access_gain_sends_layout_then_rosters() {
    let s = lab().await;
    let mut owner = Stream::open(&s.t, &s.owner.0).await;
    s.t.set_voice(&s.room(), &[s.owner.1]).await;
    assert_eq!(owner.next_data().await, roster(s.srv, s.voice, &[s.owner.1]));
    let mut g = Stream::open(&s.t, &s.outsider.0).await;
    access::changed(&s.t.state, s.srv).await;
    let before = layout(&s.t, &s.outsider.0, s.srv).await;
    assert_eq!(before.channels.iter().map(|c| c.id).collect::<Vec<_>>(), vec![s.open_text, s.open_voice]);
    let got = g.drain(&s.t, s.outsider.1).await;
    assert_eq!(got, vec![ServerEvent::LayoutChanged { server_id: s.srv, layout: before }, roster(s.srv, s.open_voice, &[])]);

    s.allow(s.outsider.1, true).await;
    access::changed(&s.t.state, s.srv).await;
    let after = layout(&s.t, &s.outsider.0, s.srv).await;
    assert_eq!(after.channels.len(), 4);
    let got = g.drain(&s.t, s.outsider.1).await;
    let want = vec![
        ServerEvent::LayoutChanged { server_id: s.srv, layout: after },
        roster(s.srv, s.open_voice, &[]),
        roster(s.srv, s.voice, &[s.owner.1]),
    ];
    assert_eq!(got, want, "сначала раскладка, потом все видимые голосовые, и пустые тоже");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_changes_end_with_latest_layout() {
    let s = lab().await;
    let mut g = Stream::open(&s.t, &s.outsider.0).await;
    let tasks: Vec<_> = (0..20)
        .map(|i| {
            let AccessTarget::Role(everyone) = s.everyone else { panic!() };
            let (state, pool, ch, srv) = (s.t.state.clone(), s.t.pool.clone(), s.text, s.srv);
            tokio::spawn(async move {
                let deny = if i % 2 == 0 { 0 } else { i64::from(perm::VIEW_CHANNEL) };
                sqlx::query("UPDATE channel_overwrites SET deny = ? WHERE channel_id = ? AND role_id = ?")
                    .bind(deny)
                    .bind(ch)
                    .bind(everyone)
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("UPDATE channels SET name = ? WHERE id = ?").bind(format!("имя {i}")).bind(ch).execute(&pool).await.unwrap();
                access::changed(&state, srv).await;
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    let layouts: Vec<ChannelLayout> = g
        .drain(&s.t, s.outsider.1)
        .await
        .into_iter()
        .filter_map(|e| match e {
            ServerEvent::LayoutChanged { layout, .. } => Some(layout),
            _ => None,
        })
        .collect();
    assert_eq!(layouts.len(), 20);
    assert_eq!(layouts.last(), Some(&layout(&s.t, &s.outsider.0, s.srv).await));
}

/// Раскладки и составы ждут одной блокировки сервера, а данные читают уже под ней.
#[tokio::test]
async fn layouts_and_rosters_take_turns() {
    let s = lab().await;
    let mut st = Stream::open(&s.t, &s.owner.0).await;
    let lock = s.t.state.inner.access_locks.of(s.srv);
    for with_layout in [true, false] {
        let turn = lock.lock().await;
        let state = s.t.state.clone();
        let srv = s.srv;
        let task = with_layout.then(|| tokio::spawn(async move { access::changed(&state, srv).await }));
        if !with_layout {
            voice::joined(&s.t.state, &s.room(), s.owner.1, "PA_1");
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(st.drain(&s.t, s.owner.1).await, vec![], "пока блокировка занята, ничего не отправляется");
        if with_layout {
            sqlx::query("UPDATE channels SET name = 'новое имя' WHERE id = ?").bind(s.text).execute(&s.t.pool).await.unwrap();
            drop(turn);
            task.unwrap().await.unwrap();
            let want = layout(&s.t, &s.owner.0, s.srv).await;
            assert!(want.channels.iter().any(|c| c.name == "новое имя"));
            let got = st.drain(&s.t, s.owner.1).await;
            assert_eq!(got[0], ServerEvent::LayoutChanged { server_id: s.srv, layout: want }, "снимок прочитан под блокировкой");
        } else {
            voice::joined(&s.t.state, &s.room(), s.viewer.1, "PA_2");
            drop(turn);
            let both = roster(s.srv, s.voice, &[s.owner.1, s.viewer.1]);
            assert_eq!(st.next_data().await, both, "состав прочитан под блокировкой");
        }
    }
}

#[tokio::test]
async fn new_member_never_sees_private_channel() {
    let s = lab().await;
    s.t.set_voice(&s.room(), &[s.owner.1]).await;
    let new = s.t.user("daru").await;
    let mut g = Stream::open(&s.t, &new.0).await;
    let code = s.invite().await;
    assert_eq!(s.t.call(Method::POST, &format!("/invites/{code}/join"), Some(&new.0), None).await.0, StatusCode::OK);
    say(&s.t, &s.owner.0, s.text, "секрет").await;
    say(&s.t, &s.owner.0, s.open_text, "всем").await;
    let got = g.drain(&s.t, new.1).await;
    let l = layout(&s.t, &new.0, s.srv).await;
    assert_eq!(l.channels.iter().map(|c| c.id).collect::<Vec<_>>(), vec![s.open_text, s.open_voice]);
    assert!(matches!(&got[0], ServerEvent::ServerUpserted { server } if server.id == s.srv), "{got:?}");
    assert!(matches!(&got[1], ServerEvent::MemberUpserted { member, .. } if member.user.id == new.1), "{got:?}");
    assert_eq!(got[2..4], [ServerEvent::LayoutChanged { server_id: s.srv, layout: l }, roster(s.srv, s.open_voice, &[])]);
    assert_eq!(got.len(), 5, "{got:?}");
    assert_eq!(text_of(got[4].clone()), "всем");
}

#[tokio::test]
async fn lagged_stream_resyncs_to_filtered_layout() {
    let s = lab().await;
    let mut g = Stream::open(&s.t, &s.outsider.0).await;
    for i in 0..1100 {
        access::publish_channel(&s.t.state, s.text, ServerEvent::MessageDeleted { channel_id: s.text, message_id: i }).await;
    }
    say(&s.t, &s.owner.0, s.open_text, "всем").await;
    assert_eq!(g.next_data().await, ServerEvent::Resync);
    let l = layout(&s.t, &s.outsider.0, s.srv).await;
    assert_eq!(l.channels.iter().map(|c| c.id).collect::<Vec<_>>(), vec![s.open_text, s.open_voice]);
    assert_eq!(text_of(g.next_data().await), "всем", "и после отставания — только его события");
}

/// Всплеск событий (например, раскладки всем участникам) не сбивает открытый поток.
#[tokio::test]
async fn burst_of_events_does_not_lag() {
    let s = lab().await;
    let mut st = Stream::open(&s.t, &s.owner.0).await;
    for _ in 0..1000 {
        publish(&s.t.state, Audience::User(s.outsider.1), ServerEvent::FriendsChanged);
    }
    assert_eq!(st.drain(&s.t, s.owner.1).await, vec![], "без Resync");
}

/// Каждое изменение из списка спецификации рассылает раскладку: после ServerUpserted и MemberUpserted.
#[tokio::test]
async fn every_change_sends_layout() {
    let s = lab().await;
    let mut st = Stream::open(&s.t, &s.owner.0).await;
    let (srv, owner, t) = (s.srv, &s.owner.0, &s.t);
    let check = |what: &str, got: Vec<ServerEvent>| {
        let layout = got.iter().position(|e| matches!(e, ServerEvent::LayoutChanged { .. })).unwrap_or_else(|| panic!("{what}: нет раскладки в {got:?}"));
        let upserted = |e: &ServerEvent| matches!(e, ServerEvent::ServerUpserted { .. } | ServerEvent::MemberUpserted { .. } | ServerEvent::MemberRemoved { .. });
        assert!(!got[layout..].iter().any(upserted), "{what}: раскладка раньше остальных: {got:?}");
    };
    macro_rules! step {
        ($what:expr, $tok:expr, $m:ident, $uri:expr, $body:expr) => {{
            let (code, v) = t.call(Method::$m, $uri.as_ref(), Some($tok), Some($body)).await;
            assert!(code.is_success(), "{}: {code} {v}", $what);
            check($what, st.drain(t, s.owner.1).await);
            v
        }};
    }
    // каналы и категории
    let v = step!("создание канала", owner, POST, format!("/servers/{srv}/channels"), json!({"name": "ещё", "kind": "voice"}));
    let ch = v["id"].as_i64().unwrap();
    step!("название канала", owner, PATCH, format!("/channels/{ch}"), json!({"name": "другой"}));
    step!("лимит канала", owner, PATCH, format!("/channels/{ch}"), json!({"user_limit": 5}));
    let v = step!("создание категории", owner, POST, format!("/servers/{srv}/categories"), json!({"name": "К"}));
    let cat = v["id"].as_i64().unwrap();
    step!("название категории", owner, PATCH, format!("/categories/{cat}"), json!({"name": "Л"}));
    let order: Vec<_> = layout(t, owner, srv).await.channels.iter().map(|c| json!({"id": c.id, "category_id": cat})).collect();
    step!("перенос", owner, PUT, format!("/servers/{srv}/layout"), json!({"categories": [cat], "channels": order}));
    step!("удаление категории", owner, DELETE, format!("/categories/{cat}"), json!({}));
    step!("удаление канала", owner, DELETE, format!("/channels/{ch}"), json!({}));
    // роли
    let (_, v) = t.call(Method::POST, &format!("/servers/{srv}/roles"), Some(owner), Some(json!({"name": "Новая"}))).await;
    let role = v["id"].as_i64().unwrap();
    step!("права роли", owner, PATCH, format!("/servers/{srv}/roles/{role}"), json!({"permissions": perm::KICK}));
    step!("выдача роли", owner, PUT, format!("/servers/{srv}/members/{}/roles", s.viewer.1), json!({"role_ids": [role]}));
    let (_, v) = t.call(Method::GET, &format!("/servers/{srv}/roles"), Some(owner), None).await;
    let roles: Vec<proto::Role> = serde_json::from_value(v).unwrap();
    let ids: Vec<i64> = roles.iter().rev().filter(|r| !r.is_everyone).map(|r| r.id).collect();
    step!("порядок ролей", owner, PUT, format!("/servers/{srv}/roles/order"), json!({"role_ids": ids}));
    step!("удаление роли", owner, DELETE, format!("/servers/{srv}/roles/{role}"), json!({}));
    // вступление и уход
    let daru = t.user("daru").await;
    step!("вступление", &daru.0, POST, format!("/invites/{}/join", s.invite().await), json!({}));
    step!("выход", &daru.0, DELETE, format!("/servers/{srv}/members/@me"), json!({}));
    let (code, v) = t.register(&s.invite().await, "neo").await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    check("регистрация", st.drain(t, s.owner.1).await);
    step!("удаление аккаунта", v["token"].as_str().unwrap(), POST, "/auth/delete", json!({"password": "password123"}));
    step!("кик", owner, DELETE, format!("/servers/{srv}/members/{}", s.viewer.1), json!({}));
    t.add_member(srv, daru.1, 0).await;
    step!("бан", owner, POST, format!("/servers/{srv}/bans"), json!({"user_id": daru.1}));
    step!("смена владельца", owner, POST, format!("/servers/{srv}/transfer"), json!({"user_id": s.outsider.1}));
    step!("создание сервера", owner, POST, "/servers", json!({"name": "Второй"}));
}

// ---------------------------------------------------------------- оборванные запросы и сбои рассылки

/// Опросить запрос не больше `polls` раз и бросить его на точке ожидания — как axum, когда клиент отключился.
/// true — запрос успел закончиться.
async fn call_dropped(t: &T, tok: &str, m: Method, uri: &str, body: serde_json::Value, polls: usize) -> bool {
    let mut request = Box::pin(t.call(m, uri, Some(tok), Some(body)));
    let mut n = 0;
    let done = std::future::poll_fn(|cx| {
        n += 1;
        match request.as_mut().poll(cx) {
            std::task::Poll::Ready((code, v)) => {
                assert!(code.is_success(), "{code} {v}");
                std::task::Poll::Ready(true)
            }
            // бросить сразу, не дожидаясь пробуждения: к нему фоновая работа уже закончилась бы
            std::task::Poll::Pending if n == polls => std::task::Poll::Ready(false),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    })
    .await;
    // бросить запрос и дать закончиться тому, что уже отдано потоку SQLite
    drop(request);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    done
}

impl Stream {
    /// Всё до ближайшей раскладки (вместе с ней).
    async fn until_layout(&mut self) -> Vec<ServerEvent> {
        let mut got = Vec::new();
        loop {
            got.push(self.next_data().await);
            if matches!(got.last(), Some(ServerEvent::LayoutChanged { .. })) {
                return got;
            }
        }
    }
}

/// Запрос бросают в каждой точке ожидания по очереди: если запись прошла, раскладка придёт обязательно.
#[tokio::test]
async fn dropped_request_still_sends_layout() {
    let s = lab().await;
    let mut st = Stream::open(&s.t, &s.owner.0).await;
    let uri = format!("/channels/{}", s.text);
    let mut dropped_after_write = 0;
    let mut polls = 0;
    for attempt in 0..500 {
        polls += 1;
        let name = format!("попытка {attempt}");
        let done = call_dropped(&s.t, &s.owner.0, Method::PATCH, &uri, json!({"name": name}), polls).await;
        let now: String = sqlx::query_scalar("SELECT name FROM channels WHERE id = ?").bind(s.text).fetch_one(&s.t.pool).await.unwrap();
        if now == name {
            let got = st.until_layout().await;
            let Some(ServerEvent::LayoutChanged { layout, .. }) = got.last() else { panic!() };
            assert!(layout.channels.iter().any(|c| c.name == name), "опросов: {polls}");
            dropped_after_write += usize::from(!done);
        }
        if done {
            if dropped_after_write > 0 {
                return;
            }
            // число опросов от раза к разу разное: этот проход не попал на ожидание после записи — ещё один
            polls = 0;
        }
    }
    panic!("ни один запрос не был брошен после записи");
}

#[tokio::test]
async fn dropped_role_change_keeps_order() {
    let s = lab().await;
    let (_, v) = s.t.call(Method::POST, &format!("/servers/{}/roles", s.srv), Some(&s.owner.0), Some(json!({"name": "Новая"}))).await;
    let role = v["id"].as_i64().unwrap();
    let mut st = Stream::open(&s.t, &s.owner.0).await;
    let uri = format!("/servers/{}/members/{}/roles", s.srv, s.viewer.1);
    let has_role = async || -> bool {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM server_member_roles WHERE role_id = ?").bind(role).fetch_one(&s.t.pool).await.unwrap();
        n > 0
    };
    let mut dropped_after_write = 0;
    let mut polls = 0;
    for _ in 0..500 {
        polls += 1;
        let before = has_role().await;
        let ids = if before { vec![] } else { vec![role] };
        let done = call_dropped(&s.t, &s.owner.0, Method::PUT, &uri, json!({"role_ids": ids}), polls).await;
        if has_role().await != before {
            let got = st.until_layout().await;
            let at = |f: fn(&ServerEvent) -> bool| got.iter().position(f);
            let server = at(|e| matches!(e, ServerEvent::ServerUpserted { .. }));
            let member = at(|e| matches!(e, ServerEvent::MemberUpserted { .. }));
            assert!(server.is_some() && server < member, "опросов {polls}: {got:?}");
            dropped_after_write += usize::from(!done);
        }
        if done {
            if dropped_after_write > 0 {
                return;
            }
            // число опросов от раза к разу разное: этот проход не попал на ожидание после записи — ещё один
            polls = 0;
        }
    }
    panic!("ни один запрос не был брошен после записи");
}

#[tokio::test]
async fn dropped_kick_finishes() {
    let s = lab().await;
    let mut owner = Stream::open(&s.t, &s.owner.0).await;
    let mut kicked = Stream::open(&s.t, &s.outsider.0).await;
    let uri = format!("/servers/{}/members/{}", s.srv, s.outsider.1);
    let mut dropped_after_write = 0;
    let mut polls = 0;
    for _ in 0..500 {
        polls += 1;
        let done = call_dropped(&s.t, &s.owner.0, Method::DELETE, &uri, json!({}), polls).await;
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM server_members WHERE server_id = ? AND user_id = ?")
            .bind(s.srv)
            .bind(s.outsider.1)
            .fetch_one(&s.t.pool)
            .await
            .unwrap();
        if n == 0 {
            while kicked.next_data().await != (ServerEvent::ServerRemoved { server_id: s.srv }) {}
            let got = owner.until_layout().await;
            assert!(got.contains(&ServerEvent::MemberRemoved { server_id: s.srv, user_id: s.outsider.1 }), "опросов {polls}: {got:?}");
            s.t.add_member(s.srv, s.outsider.1, 0).await;
            dropped_after_write += usize::from(!done);
        }
        if done {
            if dropped_after_write > 0 {
                return;
            }
            // число опросов от раза к разу разное: этот проход не попал на ожидание после записи — ещё один
            polls = 0;
        }
    }
    panic!("ни один запрос не был брошен после записи");
}

/// Отзыв приглашений не удался — уход не записан вовсе: ни удаления, ни бана, ни событий, ни изменений в правах.
#[tokio::test]
async fn leaving_is_all_or_nothing() {
    let s = lab().await;
    let (code, v) = s.t.call(Method::POST, &format!("/servers/{}/invites", s.srv), Some(&s.outsider.0), Some(json!({}))).await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    sqlx::query("CREATE TRIGGER broken BEFORE UPDATE ON invites BEGIN SELECT RAISE(ABORT, 'сбой'); END").execute(&s.t.pool).await.unwrap();
    let mut owner = Stream::open(&s.t, &s.owner.0).await;
    let mut kicked = Stream::open(&s.t, &s.outsider.0).await;
    set_row(&s.t, Object::Channel(s.open_voice), AccessTarget::User(s.outsider.1), perm::SPEAK, 0).await;
    s.t.set_voice(&format!("srv-{}-ch-{}", s.srv, s.open_voice), &[s.outsider.1]).await;
    let roster_seen = roster(s.srv, s.open_voice, &[s.outsider.1]);
    assert_eq!((owner.next_data().await, kicked.next_data().await), (roster_seen.clone(), roster_seen));
    let members = format!("/servers/{}/members", s.srv);
    for (tok, m, uri, body) in [
        (&s.outsider.0, Method::DELETE, format!("{members}/@me"), None),
        (&s.owner.0, Method::DELETE, format!("{members}/{}", s.outsider.1), None),
        (&s.owner.0, Method::POST, format!("/servers/{}/bans", s.srv), Some(json!({"user_id": s.outsider.1}))),
    ] {
        let (code, _) = s.t.call(m.clone(), &uri, Some(tok), body).await;
        assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR, "{m} {uri}");
        let left: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM server_members WHERE user_id = ?1), (SELECT COUNT(*) FROM server_bans),
             (SELECT allow FROM channel_overwrites WHERE user_id = ?1)",
        )
        .bind(s.outsider.1)
        .fetch_one(&s.t.pool)
        .await
        .unwrap();
        assert_eq!(left, (1, 0, i64::from(perm::SPEAK)), "{m} {uri}");
    }
    assert_eq!(kicked.drain(&s.t, s.outsider.1).await, vec![]);
    assert_eq!(owner.drain(&s.t, s.owner.1).await, vec![]);
    assert!(s.t.removed().is_empty(), "и из голоса никого не выкинули");
}

/// Паника в действиях после записи не отменяет пересчёт доступа.
#[tokio::test]
async fn panic_after_write_still_sends_layout() {
    let s = lab().await;
    let mut st = Stream::open(&s.t, &s.owner.0).await;
    let mut tx = s.t.pool.begin().await.unwrap();
    sqlx::query("UPDATE channels SET name = 'новое' WHERE id = ?").bind(s.text).execute(&mut *tx).await.unwrap();
    let publish = async {
        tokio::task::yield_now().await;
        if true {
            panic!("сбой рассылки");
        }
        Ok(())
    };
    assert!(access::commit(&s.t.state, tx, vec![s.srv], publish).await.is_err(), "сбой виден вызвавшему");
    let got = st.drain(&s.t, s.owner.1).await;
    let Some(ServerEvent::LayoutChanged { layout, .. }) = got.first() else { panic!("{got:?}") };
    assert!(layout.channels.iter().any(|c| c.name == "новое"));
}

/// Не удалось разослать ServerUpserted — участники получают Resync, а пересчёт всё равно идёт.
#[tokio::test]
async fn failed_publish_still_sends_layout() {
    let s = lab().await;
    let (_, v) = s.t.call(Method::POST, &format!("/servers/{}/roles", s.srv), Some(&s.owner.0), Some(json!({"name": "Новая"}))).await;
    let role = v["id"].as_i64().unwrap();
    let mut st = Stream::open(&s.t, &s.owner.0).await;
    // этот столбец нужен ServerUpserted, но не расчёту доступа
    sqlx::query("ALTER TABLE server_roles RENAME COLUMN hoist TO broken").execute(&s.t.pool).await.unwrap();
    let uri = format!("/servers/{}/members/{}/roles", s.srv, s.viewer.1);
    let (code, v) = s.t.call(Method::PUT, &uri, Some(&s.owner.0), Some(json!({"role_ids": [role]}))).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    let got = st.drain(&s.t, s.owner.1).await;
    assert_eq!(got[0], ServerEvent::Resync);
    assert!(matches!(got[1], ServerEvent::LayoutChanged { .. }), "{got:?}");
}

// ---------------------------------------------------------------- очерёдность событий чата

/// Подождать, пока начатые запросы дойдут до блокировки канала.
async fn settle() {
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
}

async fn react(s: &Lab, tok: &str, mid: i64, name: &str) -> StatusCode {
    s.t.call(Method::PUT, &format!("/messages/{mid}/reactions/{name}"), Some(tok), None).await.0
}

async fn post(s: &Lab, ch: i64) -> proto::Message {
    let (code, v) = s.t.call(Method::POST, &format!("/channels/{ch}/messages"), Some(&s.owner.0), Some(json!({"content": "x"}))).await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    serde_json::from_value(v).unwrap()
}

async fn last_message(s: &Lab) -> i64 {
    sqlx::query_scalar("SELECT MAX(id) FROM messages").fetch_one(&s.t.pool).await.unwrap()
}

/// Канал и ЛС: события чата в обоих идут по очереди. Второй участник ЛС — viewer.
async fn chats(s: &Lab) -> [i64; 2] {
    sqlx::query("UPDATE users SET dm_from_servers = 1").execute(&s.t.pool).await.unwrap();
    let (code, v) = s.t.call(Method::POST, "/dms", Some(&s.owner.0), Some(json!({"user_id": s.viewer.1}))).await;
    assert!(code.is_success(), "{code} {v}");
    let dm = v["id"].as_i64().unwrap();
    [s.open_text, dm]
}

#[tokio::test]
async fn reactions_are_reloaded_in_turn() {
    let s = lab().await;
    for ch in chats(&s).await {
        let mid = post(&s, ch).await.id;
        let mut st = Stream::open(&s.t, &s.viewer.0).await;
        let lock = s.t.state.inner.publish_locks.of(ch);
        let turn = lock.lock().await;
        let first = react(&s, &s.owner.0, mid, "fire");
        let second = async {
            settle().await;
            react(&s, &s.viewer.0, mid, "heart").await
        };
        let release = async {
            settle().await;
            settle().await;
            assert_eq!(st.drain(&s.t, s.viewer.1).await, vec![], "пока блокировка занята, ничего не отправляется");
            drop(turn);
        };
        let (a, b, ()) = tokio::join!(first, second, release);
        assert_eq!((a, b), (StatusCode::NO_CONTENT, StatusCode::NO_CONTENT));
        let got = st.drain(&s.t, s.viewer.1).await;
        assert_eq!(got.len(), 2, "{got:?}");
        for e in got {
            let ServerEvent::ReactionsChanged { reactions, .. } = e else { panic!("{e:?}") };
            let names: Vec<&str> = reactions.iter().map(|r| r.name.as_str()).collect();
            assert_eq!(names, ["fire", "heart"], "в каждом событии — все реакции, порядок отправки не важен");
        }
    }
}

#[tokio::test]
async fn deleted_message_never_comes_back() {
    let s = lab().await;
    for ch in chats(&s).await {
        let before = last_message(&s).await;
        let mut st = Stream::open(&s.t, &s.viewer.0).await;
        let lock = s.t.state.inner.publish_locks.of(ch);
        let turn = lock.lock().await;
        let delete = async {
            settle().await;
            let mid = last_message(&s).await;
            assert!(mid > before, "сообщение уже записано, событие ещё не отправлено");
            s.t.call(Method::DELETE, &format!("/messages/{mid}"), Some(&s.owner.0), None).await.0
        };
        let release = async {
            settle().await;
            settle().await;
            assert_eq!(st.drain(&s.t, s.viewer.1).await, vec![], "пока блокировка занята, ничего не отправляется");
            drop(turn);
        };
        let (sent, deleted, ()) = tokio::join!(post(&s, ch), delete, release);
        assert_eq!((sent.content.as_str(), deleted), ("x", StatusCode::NO_CONTENT), "ответы прежние");
        let got = st.drain(&s.t, s.viewer.1).await;
        assert_eq!(got, vec![ServerEvent::MessageDeleted { channel_id: ch, message_id: sent.id }], "удалённое сообщение не отправляется");
    }
}

#[tokio::test]
async fn no_reactions_event_for_deleted_message() {
    let s = lab().await;
    for ch in chats(&s).await {
        let mid = post(&s, ch).await.id;
        let mut st = Stream::open(&s.t, &s.viewer.0).await;
        let lock = s.t.state.inner.publish_locks.of(ch);
        let turn = lock.lock().await;
        let delete = async {
            settle().await;
            s.t.call(Method::DELETE, &format!("/messages/{mid}"), Some(&s.owner.0), None).await.0
        };
        let release = async {
            settle().await;
            settle().await;
            assert_eq!(st.drain(&s.t, s.viewer.1).await, vec![], "пока блокировка занята, ничего не отправляется");
            drop(turn);
        };
        let (reacted, deleted, ()) = tokio::join!(react(&s, &s.owner.0, mid, "fire"), delete, release);
        assert_eq!((reacted, deleted), (StatusCode::NO_CONTENT, StatusCode::NO_CONTENT));
        assert_eq!(st.drain(&s.t, s.viewer.1).await, vec![ServerEvent::MessageDeleted { channel_id: ch, message_id: mid }]);
    }
}

/// Реакция, поставленная до отправки самого сообщения, в нём уже есть: иначе клиент заменил бы её пустым списком.
#[tokio::test]
async fn late_message_carries_current_reactions() {
    let s = lab().await;
    for ch in chats(&s).await {
        let mut st = Stream::open(&s.t, &s.viewer.0).await;
        let lock = s.t.state.inner.publish_locks.of(ch);
        let turn = lock.lock().await;
        let reaction = async {
            settle().await;
            react(&s, &s.owner.0, last_message(&s).await, "fire").await
        };
        let release = async {
            settle().await;
            settle().await;
            assert_eq!(st.drain(&s.t, s.viewer.1).await, vec![], "пока блокировка занята, ничего не отправляется");
            drop(turn);
        };
        let (sent, reacted, ()) = tokio::join!(post(&s, ch), reaction, release);
        assert_eq!((sent.reactions.len(), reacted), (0, StatusCode::NO_CONTENT), "ответы прежние");
        let got = st.drain(&s.t, s.viewer.1).await;
        assert!(matches!(&got[0], ServerEvent::MessageCreated { message } if message.reactions.len() == 1), "{got:?}");
        assert!(matches!(&got[1..], [ServerEvent::ReactionsChanged { reactions, .. }] if reactions.len() == 1), "{got:?}");
    }
}

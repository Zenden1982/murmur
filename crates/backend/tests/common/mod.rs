//! Общее для интеграционных тестов: in-memory SQLite, без сети, мок LiveKit RoomService.
#![allow(dead_code)]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use backend::{AppState, access::Object, config::LiveKitConfig, ratelimit::RateLimiter};
use base64::Engine;
use http_body_util::BodyExt;
use livekit_api::access_token::AccessToken;
use proto::{
    AccessInfo, AccessTarget, AuthResponse, ChannelKind, ChannelLayout, ErrorBody, Invite, Message, ServerEvent, UnreadChannel, VoiceRoster,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tower::ServiceExt;

pub const LK_KEY: &str = "APItestkey";
pub const LK_SECRET: &str = "test-secret-test-secret-test-secret-0123";
pub const LK_URL: &str = "wss://lk.example.test";

pub struct T {
    pub app: Router,
    pub pool: sqlx::SqlitePool,
    pub state: AppState,
    pub uploads: std::path::PathBuf,
    pub rooms: Arc<MockRooms>,
}

pub async fn setup_with_limit(limit: u32) -> T {
    setup_inner(limit, None, None).await
}

/// Сервер с включённым Klipy (файлы кладут в кеш через `Klipy::seed_media`, сеть не нужна).
pub async fn setup_with_klipy(klipy: backend::gifs::Klipy) -> T {
    setup_inner(1000, None, Some(klipy)).await
}

/// Сервер с «upstream обновлений» (официальный сервер) — см. releases::Upstream.
pub async fn setup_with_upstream(up: backend::releases::Upstream) -> T {
    setup_inner(1000, Some(up), None).await
}

async fn setup_inner(limit: u32, upstream: Option<backend::releases::Upstream>, klipy: Option<backend::gifs::Klipy>) -> T {
    setup_on(memory_db().await, limit, upstream, klipy)
}

async fn memory_db() -> sqlx::SqlitePool {
    let opts: SqliteConnectOptions = "sqlite::memory:".parse().unwrap();
    // одно соединение — одна in-memory база на тест
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        // проверка соединения, оборванная вместе с запросом, закрывает его — а с ним пропала бы и база
        .test_before_acquire(false)
        .connect_with(opts.foreign_keys(true))
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    pool
}

/// Сервер, где потоки событий перепроверяют сеанс с этим периодом.
pub async fn setup_with_recheck(period: Duration) -> T {
    setup_full(memory_db().await, 1000, None, None, period)
}

fn setup_on(
    pool: sqlx::SqlitePool,
    limit: u32,
    upstream: Option<backend::releases::Upstream>,
    klipy: Option<backend::gifs::Klipy>,
) -> T {
    setup_full(pool, limit, upstream, klipy, backend::events::SESSION_RECHECK)
}

fn setup_full(
    pool: sqlx::SqlitePool,
    limit: u32,
    upstream: Option<backend::releases::Upstream>,
    klipy: Option<backend::gifs::Klipy>,
    recheck: Duration,
) -> T {
    let lk = LiveKitConfig {
        public_url: LK_URL.into(),
        api_key: LK_KEY.into(),
        api_secret: LK_SECRET.into(),
    };
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let uploads = std::env::temp_dir().join(format!(
        "murmur-test-uploads-{}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let state = AppState::with_limiter(
        pool.clone(),
        lk,
        1,
        RateLimiter::new(limit, Duration::from_secs(300)),
        uploads.clone(),
        uploads.join("releases"),
    );
    let rooms = Arc::new(MockRooms::default());
    let mut state = state.with_rooms(rooms.clone()).with_session_recheck(recheck);
    if let Some(up) = upstream {
        state = state.with_upstream(up);
    }
    if let Some(k) = klipy {
        state = state.with_klipy(k);
    }
    T {
        rooms,
        app: backend::router(state.clone()),
        pool,
        state,
        uploads,
    }
}

impl Drop for T {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.uploads);
    }
}

pub async fn setup() -> T {
    setup_with_limit(1000).await
}

impl T {
    pub async fn call(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        self.call_from(method, uri, token, body, "203.0.113.1")
            .await
    }

    pub async fn call_from(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
        ip: &str,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-forwarded-for", ip);
        if let Some(t) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let req = match body {
            Some(b) => req
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let v = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, v)
    }

    /// Сырое тело (загрузка файла). Возвращает статус, JSON (если есть) и заголовки.
    pub async fn call_raw(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Vec<u8>,
    ) -> (StatusCode, Value, axum::http::HeaderMap, Vec<u8>) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-forwarded-for", "203.0.113.1");
        if let Some(t) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let req = req
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::from(body))
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
        let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, v, headers, bytes)
    }

    pub async fn admin(&self) -> String {
        backend::create_user(&self.pool, "admin", "admin-password", true)
            .await
            .unwrap();
        self.login("admin", "admin-password").await
    }

    pub async fn login(&self, name: &str, password: &str) -> String {
        let (s, v) = self
            .call(
                Method::POST,
                "/auth/login",
                None,
                Some(json!({"name": name, "password": password})),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        serde_json::from_value::<AuthResponse>(v).unwrap().token
    }

    pub async fn invite(&self, admin: &str, body: Value) -> Invite {
        let (s, v) = self
            .call(Method::POST, "/invites", Some(admin), Some(body))
            .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        serde_json::from_value(v).unwrap()
    }

    pub async fn register(&self, code: &str, name: &str) -> (StatusCode, Value) {
        self.call(
            Method::POST,
            "/auth/register",
            None,
            Some(json!({"invite_code": code, "name": name, "password": "password123"})),
        )
        .await
    }
}

pub fn err(v: &Value) -> String {
    serde_json::from_value::<ErrorBody>(v.clone())
        .map(|e| e.error)
        .unwrap_or_default()
}


pub async fn next_event(body: &mut Body, buf: &mut String) -> ServerEvent {
    loop {
        if let Some(end) = buf.find("\n\n") {
            let block: String = buf.drain(..end + 2).collect();
            if let Some(data) = block.lines().find_map(|l| l.strip_prefix("data:")) {
                return serde_json::from_str(data.trim()).unwrap();
            }
            continue;
        }
        let frame = tokio::time::timeout(Duration::from_secs(5), body.frame())
            .await
            .expect("событие не пришло")
            .expect("поток закрыт")
            .unwrap();
        if let Ok(data) = frame.into_data() {
            buf.push_str(std::str::from_utf8(&data).unwrap());
        }
    }
}

/// Мок RoomService: что «сейчас в комнатах» и кого выкинули.
#[derive(Default)]
pub struct MockRooms {
    pub listing: Mutex<Vec<(String, Vec<String>)>>,
    pub removed: Mutex<Vec<(String, String)>>,
    /// Вызовы set_sources: (комната, identity, источники).
    pub sources: Mutex<Vec<(String, String, Vec<String>)>>,
    /// Сколько следующих remove вернут ошибку (человек остаётся в комнате).
    pub fail_remove: AtomicUsize,
    /// remove не отвечает никогда.
    pub hang_remove: AtomicBool,
    /// Сколько следующих set_sources ответят с задержкой (и только потом подействуют).
    pub slow_sources: AtomicUsize,
    /// Сколько следующих set_sources вернут ошибку (права не меняются).
    pub fail_sources: AtomicUsize,
    /// Сколько следующих list вернут ошибку.
    pub fail_list: AtomicUsize,
}

/// Отсчитать один вызов; false — счётчик уже на нуле.
fn take(n: &AtomicUsize) -> bool {
    n.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok()
}

impl MockRooms {
    pub fn sources(&self) -> Vec<(String, String, Vec<String>)> {
        self.sources.lock().unwrap().clone()
    }
}

impl backend::voice::Rooms for MockRooms {
    fn list(&self) -> backend::voice::BoxFut<'_, anyhow::Result<backend::voice::RoomListing>> {
        if take(&self.fail_list) {
            return Box::pin(async { Err(anyhow::anyhow!("LiveKit недоступен")) });
        }
        let v = self.listing.lock().unwrap().clone();
        Box::pin(async move { Ok(v) })
    }
    fn remove<'a>(&'a self, room: &'a str, identity: &'a str) -> backend::voice::BoxFut<'a, anyhow::Result<()>> {
        if self.hang_remove.load(Ordering::SeqCst) {
            return Box::pin(std::future::pending());
        }
        if take(&self.fail_remove) {
            return Box::pin(async { Err(anyhow::anyhow!("LiveKit недоступен")) });
        }
        self.removed.lock().unwrap().push((room.to_string(), identity.to_string()));
        // как настоящий LiveKit: человека больше нет в комнате
        if let Some((_, ids)) = self.listing.lock().unwrap().iter_mut().find(|(r, _)| r == room) {
            ids.retain(|i| i != identity);
        }
        Box::pin(async { Ok(()) })
    }
    fn set_sources<'a>(
        &'a self,
        room: &'a str,
        identity: &'a str,
        sources: &'a [&'static str],
    ) -> backend::voice::BoxFut<'a, anyhow::Result<()>> {
        if take(&self.fail_sources) {
            return Box::pin(async { Err(anyhow::anyhow!("LiveKit недоступен")) });
        }
        let slow = take(&self.slow_sources);
        Box::pin(async move {
            if slow {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            self.sources.lock().unwrap().push((room.to_string(), identity.to_string(), sources.iter().map(|s| s.to_string()).collect()));
            Ok(())
        })
    }
}

impl T {
    /// Обычный пользователь (не админ инстанса), сразу с сессией.
    pub async fn user(&self, name: &str) -> (String, i64) {
        let u = backend::create_user(&self.pool, name, "password123", false).await.unwrap();
        (self.login(name, "password123").await, u.id)
    }

    pub async fn create_server(&self, tok: &str, name: &str) -> proto::Server {
        let (s, v) = self.call(Method::POST, "/servers", Some(tok), Some(json!({"name": name}))).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        serde_json::from_value(v).unwrap()
    }

    /// Добавить участника напрямую: с @everyone и, если `position` > 0, с ролью этой позиции
    /// (новый сервер: 1 модератор, 2 админ).
    pub async fn add_member(&self, server: i64, user: i64, position: i32) {
        sqlx::query(
            "INSERT INTO server_members (server_id, user_id, role_id, joined_at)
             SELECT ?, ?, id, 0 FROM server_roles WHERE server_id = ? AND is_default = 1",
        )
        .bind(server).bind(user).bind(server)
        .execute(&self.pool).await.unwrap();
        if position > 0 {
            let role: i64 = sqlx::query_scalar("SELECT id FROM server_roles WHERE server_id = ? AND position = ?")
                .bind(server).bind(position)
                .fetch_one(&self.pool).await.unwrap();
            sqlx::query("INSERT INTO server_member_roles (server_id, user_id, role_id) VALUES (?, ?, ?)")
                .bind(server).bind(user).bind(role)
                .execute(&self.pool).await.unwrap();
            sqlx::query("UPDATE server_members SET role_id = ? WHERE server_id = ? AND user_id = ?")
                .bind(role).bind(server).bind(user)
                .execute(&self.pool).await.unwrap();
        }
    }

    /// Подставить «кто в комнате» и сверить присутствие (как после вебхуков).
    pub async fn set_voice(&self, room: &str, ids: &[i64]) {
        {
            let mut l = self.rooms.listing.lock().unwrap();
            l.retain(|(r, _)| r != room);
            l.push((room.to_string(), ids.iter().map(|i| i.to_string()).collect()));
        }
        backend::voice::reconcile(&self.state).await.unwrap();
    }

    pub fn removed(&self) -> Vec<(String, String)> {
        self.rooms.removed.lock().unwrap().clone()
    }
}

/// Записать строку прав напрямую в базу (прежняя строка этой цели заменяется).
pub async fn set_row(t: &T, obj: Object, target: AccessTarget, allow: u32, deny: u32) {
    let (table, col, id) = match obj {
        Object::Channel(id) => ("channel_overwrites", "channel_id", id),
        Object::Category(id) => ("category_overwrites", "category_id", id),
    };
    let (role, user) = match target {
        AccessTarget::Role(r) => (Some(r), None),
        AccessTarget::User(u) => (None, Some(u)),
    };
    sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table} WHERE {col} = ? AND role_id IS ? AND user_id IS ?")))
        .bind(id)
        .bind(role)
        .bind(user)
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("INSERT INTO {table} ({col}, role_id, user_id, allow, deny) VALUES (?, ?, ?, ?, ?)")))
        .bind(id)
        .bind(role)
        .bind(user)
        .bind(i64::from(allow))
        .bind(i64::from(deny))
        .execute(&t.pool)
        .await
        .unwrap();
}

/// Ждать (до 2 с), пока условие не станет верным: права в голосе пересчитываются в фоне (tokio::spawn).
pub async fn eventually(what: &str, f: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "не дождались: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// ---------------------------------------------------------------- вебхук и токены LiveKit

pub fn signed(body: &str, secret: &str) -> String {
    let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(body.as_bytes()));
    AccessToken::with_api_key(LK_KEY, secret).with_sha256(&hash).to_jwt().unwrap()
}

pub async fn hook_with(t: &T, body: String, secret: &str) -> StatusCode {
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

pub async fn hook(t: &T, event: &str, room: &str, identity: &str, sid: &str) {
    let body = format!(r#"{{"event":"{event}","room":{{"name":"{room}"}},"participant":{{"identity":"{identity}","sid":"{sid}"}}}}"#);
    assert_eq!(hook_with(t, body, LK_SECRET).await, StatusCode::OK);
}

/// Права из токена в ответе на вход в голос.
pub fn grants_of(v: serde_json::Value) -> livekit_api::access_token::VideoGrants {
    let j: proto::JoinResponse = serde_json::from_value(v).unwrap();
    livekit_api::access_token::TokenVerifier::with_api_key(LK_KEY, LK_SECRET).verify(&j.livekit_token).unwrap().video
}

// ---------------------------------------------------------------- база в файле и чужая запись посреди запроса

/// Сервер с базой в файле, как в работе (WAL, несколько соединений), и отдельное соединение для чужой записи.
pub struct OnDisk {
    pub t: T,
    other: sqlx::SqliteConnection,
    dir: std::path::PathBuf,
}

pub async fn setup_on_disk() -> OnDisk {
    use sqlx::ConnectOptions;
    static N: AtomicUsize = AtomicUsize::new(0);
    // Windows выдаёт номера процессов повторно, а после упавшего теста папка остаётся: без времени в имени
    // новый запуск мог открыть старую базу.
    let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("murmur-test-db-{}-{started}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let path = dir.join("app.db");
    let pool = backend::connect(&format!("sqlite://{}", path.display().to_string().replace('\\', "/"))).await.unwrap();
    // чужая запись не ждёт: занято — значит, запрос уже держит право записи
    let other = SqliteConnectOptions::new().filename(&path).busy_timeout(Duration::ZERO).connect().await.unwrap();
    OnDisk { t: setup_on(pool, 1000, None, None), other, dir }
}

impl OnDisk {
    /// Выполнить запрос, а на каждой точке ожидания фиксировать чужую запись.
    pub async fn call_with_conflicts(&mut self, method: Method, uri: &str, token: &str, body: Value) -> (StatusCode, Value) {
        self.call_with_writes(method, uri, token, body, "UPDATE servers SET created_at = created_at + 1").await
    }

    /// То же с этой чужой записью.
    pub async fn call_with_writes(&mut self, method: Method, uri: &str, token: &str, body: Value, write: &'static str) -> (StatusCode, Value) {
        let (answer, committed, _) = self.call_with_writes_after(0, method, uri, token, body, write).await;
        assert!(committed > 0, "ни одной чужой записи посреди запроса");
        answer
    }

    /// То же, но первые `skip` точек ожидания — без чужой записи: так она попадает в разные места запроса.
    /// Возвращает ответ, сколько раз чужая запись прошла и сколько всего было точек ожидания.
    pub async fn call_with_writes_after(
        &mut self,
        skip: usize,
        method: Method,
        uri: &str,
        token: &str,
        body: Value,
        write: &'static str,
    ) -> ((StatusCode, Value), usize, usize) {
        let mut request = Box::pin(self.t.call(method, uri, Some(token), Some(body)));
        let (mut committed, mut waits) = (0, 0);
        loop {
            let polled = std::future::poll_fn(|cx| std::task::Poll::Ready(request.as_mut().poll(cx))).await;
            if let std::task::Poll::Ready(answer) = polled {
                return (answer, committed, waits);
            }
            // дать потоку SQLite закончить начатое запросом
            tokio::time::sleep(Duration::from_millis(5)).await;
            waits += 1;
            if waits <= skip {
                continue;
            }
            match sqlx::query(write).execute(&mut self.other).await {
                Ok(_) => committed += 1,
                Err(sqlx::Error::Database(e)) if e.message().contains("locked") => {}
                Err(e) => panic!("{e}"),
            }
        }
    }

    pub async fn close(self) {
        use sqlx::Connection;
        self.other.close().await.unwrap();
        self.t.pool.close().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ---------------------------------------------------------------- доступ к каналам: сервер №1, поток событий, запросы правки прав

/// Заведомо несуществующий id (канал, категория, сообщение, вложение).
pub const MISSING: i64 = 999_999;

/// Сервер №1: владелец, обычный участник и человек с ролью «Админ» (без ADMINISTRATOR); текстовый и голосовой каналы.
pub struct S {
    pub t: T,
    pub srv: i64,
    pub owner: (String, i64),
    pub user: (String, i64),
    pub admin: (String, i64),
    pub text: i64,
    pub voice: i64,
    pub everyone: AccessTarget,
}

pub async fn stage() -> S {
    let t = setup().await;
    let owner = t.user("okabe").await;
    let user = t.user("mayuri").await;
    let admin = t.user("daru").await;
    let srv = t.create_server(&owner.0, "Лаб").await;
    t.add_member(srv.id, user.1, 0).await;
    t.add_member(srv.id, admin.1, 2).await;
    let l = layout(&t, &owner.0, srv.id).await;
    let of = |k| l.channels.iter().find(|c| c.kind == k).unwrap().id;
    let everyone = srv.roles.iter().find(|r| r.is_everyone).unwrap().id;
    S { srv: srv.id, text: of(ChannelKind::Text), voice: of(ChannelKind::Voice), everyone: AccessTarget::Role(everyone), t, owner, user, admin }
}

/// Права роли на сервере — напрямую в базу.
pub async fn set_role_perms(t: &T, role: AccessTarget, perms: u32) {
    let AccessTarget::Role(id) = role else { panic!("нужна роль") };
    sqlx::query("UPDATE server_roles SET permissions = ? WHERE id = ?").bind(i64::from(perms)).bind(id).execute(&t.pool).await.unwrap();
}

pub async fn role_at(t: &T, srv: i64, position: i32) -> AccessTarget {
    let id = sqlx::query_scalar("SELECT id FROM server_roles WHERE server_id = ? AND position = ?")
        .bind(srv)
        .bind(position)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    AccessTarget::Role(id)
}

pub async fn layout(t: &T, tok: &str, srv: i64) -> ChannelLayout {
    let (s, v) = t.call(Method::GET, &format!("/servers/{srv}/channels"), Some(tok), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

impl S {
    pub async fn status(&self, tok: &str, m: Method, uri: &str, body: Option<Value>) -> StatusCode {
        self.t.call(m, uri, Some(tok), body).await.0
    }

    pub async fn channel(&self, name: &str, kind: &str, category: Option<i64>) -> i64 {
        let body = json!({"name": name, "kind": kind, "category_id": category});
        let (s, v) = self.t.call(Method::POST, &format!("/servers/{}/channels", self.srv), Some(&self.owner.0), Some(body)).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        v["id"].as_i64().unwrap()
    }

    pub async fn category(&self, name: &str) -> i64 {
        let (s, v) = self.t.call(Method::POST, &format!("/servers/{}/categories", self.srv), Some(&self.owner.0), Some(json!({"name": name}))).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        v["id"].as_i64().unwrap()
    }

    pub async fn upload(&self, tok: &str) -> i64 {
        let png = include_bytes!("../../../client/assets/icon-32.png").to_vec();
        let (s, v, _, _) = self.t.call_raw(Method::POST, "/uploads?name=a.png", Some(tok), png).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        v["id"].as_i64().unwrap()
    }

    pub async fn try_say(&self, tok: &str, ch: i64, attachments: &[i64]) -> (StatusCode, Value) {
        self.t
            .call(Method::POST, &format!("/channels/{ch}/messages"), Some(tok), Some(json!({"content": "x", "attachments": attachments})))
            .await
    }

    pub async fn say(&self, tok: &str, ch: i64, attachments: &[i64]) -> Message {
        let (s, v) = self.try_say(tok, ch, attachments).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        serde_json::from_value(v).unwrap()
    }

    pub async fn join(&self, tok: &str, ch: i64) -> (StatusCode, Value) {
        self.t.call(Method::POST, &format!("/channels/{ch}/join"), Some(tok), None).await
    }

    pub async fn summon(&self, tok: &str, ch: i64, target: i64) -> (StatusCode, Value) {
        self.t.call(Method::POST, &format!("/channels/{ch}/summon"), Some(tok), Some(json!({"user_id": target}))).await
    }

    pub async fn history(&self, tok: &str, ch: i64, query: &str) -> Vec<Message> {
        let (s, v) = self.t.call(Method::GET, &format!("/channels/{ch}/messages{query}"), Some(tok), None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        serde_json::from_value(v).unwrap()
    }

    /// Каналы сервера с непрочитанными.
    pub async fn unread(&self, tok: &str) -> Vec<i64> {
        let (s, v) = self.t.call(Method::GET, "/unread", Some(tok), None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let list: Vec<UnreadChannel> = serde_json::from_value(v).unwrap();
        list.into_iter().map(|u| u.channel_id).collect()
    }

    pub async fn rosters(&self, tok: &str) -> Vec<VoiceRoster> {
        let (s, v) = self.t.call(Method::GET, &format!("/servers/{}/voice", self.srv), Some(tok), None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        serde_json::from_value(v).unwrap()
    }

    /// Каналы, которые человек видит в раскладке.
    pub async fn visible(&self, tok: &str) -> Vec<i64> {
        layout(&self.t, tok, self.srv).await.channels.iter().map(|c| c.id).collect()
    }

    pub fn room(&self, ch: i64) -> String {
        format!("srv-{}-ch-{ch}", self.srv)
    }
}

/// Открытый поток событий человека.
pub struct Stream(Body, String);

impl Stream {
    pub async fn open(t: &T, tok: &str) -> Stream {
        let req = Request::builder().uri("/events").header(header::AUTHORIZATION, format!("Bearer {tok}")).body(Body::empty()).unwrap();
        let mut s = Stream(t.app.clone().oneshot(req).await.unwrap().into_body(), String::new());
        assert_eq!(s.next().await, ServerEvent::Hello);
        s
    }

    pub async fn next(&mut self) -> ServerEvent {
        next_event(&mut self.0, &mut self.1).await
    }

    /// Дождаться сообщения с этим id.
    pub async fn message(&mut self, id: i64) {
        while !matches!(self.next().await, ServerEvent::MessageCreated { message } if message.id == id) {}
    }
}

pub const LOCKOUT: &str = "Так вы потеряете доступ к этим настройкам";

/// Адрес канала или категории.
pub fn base(obj: Object) -> String {
    match obj {
        Object::Channel(id) => format!("/channels/{id}"),
        Object::Category(id) => format!("/categories/{id}"),
    }
}

/// Адрес строки прав.
pub fn row_uri(obj: Object, target: AccessTarget) -> String {
    let (kind, id) = match target {
        AccessTarget::Role(id) => ("role", id),
        AccessTarget::User(id) => ("user", id),
    };
    format!("{}/access/{kind}/{id}", base(obj))
}

pub fn bits(allow: u32, deny: u32, clear: u32) -> Option<Value> {
    Some(json!({"allow": allow, "deny": deny, "clear": clear}))
}

/// Все строки прав и связь каналов: (объект, role_id, user_id, allow, deny) и (канал, perms_synced).
pub type Dump = (Vec<(String, Option<i64>, Option<i64>, i64, i64)>, Vec<(i64, bool)>);

impl S {
    pub async fn patch(&self, tok: &str, obj: Object, target: AccessTarget, masks: [u32; 3]) -> (StatusCode, Value) {
        self.t.call(Method::PATCH, &row_uri(obj, target), Some(tok), bits(masks[0], masks[1], masks[2])).await
    }

    pub async fn del(&self, tok: &str, obj: Object, target: AccessTarget) -> (StatusCode, Value) {
        self.t.call(Method::DELETE, &row_uri(obj, target), Some(tok), None).await
    }

    pub async fn private(&self, tok: &str, obj: Object, on: bool) -> (StatusCode, Value) {
        self.t.call(Method::PUT, &format!("{}/private", base(obj)), Some(tok), Some(json!({"private": on}))).await
    }

    pub async fn sync(&self, tok: &str, ch: i64) -> (StatusCode, Value) {
        self.t.call(Method::POST, &format!("/channels/{ch}/access/sync"), Some(tok), None).await
    }

    pub async fn access(&self, obj: Object) -> AccessInfo {
        ok_info(self.t.call(Method::GET, &format!("{}/access", base(obj)), Some(&self.owner.0), None).await)
    }

    /// Строка прав по ответу `access`: (allow, deny).
    pub async fn row(&self, obj: Object, target: AccessTarget) -> Option<(u32, u32)> {
        self.access(obj).await.overwrites.iter().find(|o| o.target == target).map(|o| (o.allow, o.deny))
    }

    pub async fn dump(&self) -> Dump {
        let rows = sqlx::query_as(
            "SELECT 'ch' || channel_id, role_id, user_id, allow, deny FROM channel_overwrites
             UNION ALL SELECT 'cat' || category_id, role_id, user_id, allow, deny FROM category_overwrites ORDER BY 1, 2, 3",
        )
        .fetch_all(&self.t.pool)
        .await
        .unwrap();
        (rows, sqlx::query_as("SELECT id, perms_synced FROM channels ORDER BY id").fetch_all(&self.t.pool).await.unwrap())
    }

    /// Связь канала с категорией — напрямую в базу.
    pub async fn link(&self, ch: i64, on: bool) {
        sqlx::query("UPDATE channels SET perms_synced = ? WHERE id = ?").bind(on).bind(ch).execute(&self.t.pool).await.unwrap();
    }

    /// Новая роль под остальными (позиция 1; прежние сдвигаются вверх).
    pub async fn low_role(&self, name: &str) -> AccessTarget {
        let uri = format!("/servers/{}/roles", self.srv);
        let (code, v) = self.t.call(Method::POST, &uri, Some(&self.owner.0), Some(json!({"name": name}))).await;
        assert_eq!(code, StatusCode::CREATED, "{v}");
        AccessTarget::Role(v["id"].as_i64().unwrap())
    }
}

pub fn ok_info((code, v): (StatusCode, Value)) -> AccessInfo {
    assert_eq!(code, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

#[track_caller]
pub fn assert_invalid((code, v): (StatusCode, Value), what: &str) {
    assert_eq!((code, err(&v)), (StatusCode::UNPROCESSABLE_ENTITY, "validation".to_string()), "{what}: {v}");
}

#[track_caller]
pub fn assert_lockout((code, v): (StatusCode, Value), what: &str) {
    assert_eq!((code, v["message"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some(LOCKOUT)), "{what}: {v}");
}

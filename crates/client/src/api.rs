//! HTTP-клиент бэкенда Murmur (типы — из `proto`).

use std::time::Duration;

use proto::{
    AccessInfo, AccessPatch, AccessTarget, Attachment, AuthResponse, Ban, Category, Channel, ChannelLayout, CreateInviteRequest, ErrorBody, Invite,
    InvitePreview, JoinResponse, LoginRequest, Member, Message, RegisterRequest, SendMessageRequest, Server, User,
    VoiceRoster,
};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::search::SearchParams;

#[derive(Debug, Clone)]
pub struct ApiError {
    /// Машинный код (`bad_credentials`, `name_taken`, …) или `network`.
    pub code: String,
    pub message: String,
    /// Исходный текст сервера (для `validation` — что именно не так).
    pub detail: String,
}

impl ApiError {
    fn network(e: reqwest::Error) -> Self {
        let message = if e.is_timeout() {
            "Сервер не ответил вовремя. Проверьте интернет.".to_string()
        } else if e.is_connect() {
            "Не удалось подключиться к серверу.".to_string()
        } else {
            format!("Ошибка сети: {e}")
        };
        Self { code: "network".into(), message, detail: String::new() }
    }

    pub fn is_unauthorized(&self) -> bool {
        self.code == "unauthorized"
    }

    /// Текст для человека: пояснение бэкенда (почему нельзя или что не так), а если его нет — общий.
    pub fn explain(&self) -> String {
        let mut chars = self.detail.chars();
        match chars.next() {
            Some(c) if matches!(self.code.as_str(), "validation" | "forbidden") => c.to_uppercase().chain(chars).collect(),
            _ => self.message.clone(),
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

pub type ApiResult<T> = Result<T, ApiError>;

/// Старые серверы возвращают 404 без JSON. Ошибку API на том же статусе нужно показать.
fn notify_settings_404(body: &[u8]) -> ApiResult<Option<Vec<proto::NotifySetting>>> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else { return Ok(None) };
    Err(humanize(StatusCode::NOT_FOUND, serde_json::from_value(value).ok()))
}

/// Переводит ответ сервера с ошибкой в понятный текст (сервер шлёт английские сообщения).
fn humanize(status: StatusCode, body: Option<ErrorBody>) -> ApiError {
    let (code, server_msg) = match body {
        Some(b) => (b.error, b.message),
        None => (format!("http_{}", status.as_u16()), String::new()),
    };
    let message = match code.as_str() {
        "bad_credentials" => "Неверный ник или пароль.".to_string(),
        "invalid_invite" => "Приглашение недействительно: неверный код, истёк срок или уже использовано.".to_string(),
        "name_taken" => "Этот ник уже занят. Приглашение не потрачено — выберите другой.".to_string(),
        "rate_limited" => "Слишком много попыток. Подождите несколько минут.".to_string(),
        "unauthorized" => "Сессия истекла — войдите заново.".to_string(),
        "forbidden" => "Недостаточно прав.".to_string(),
        "not_found" => "Не найдено.".to_string(),
        "validation" => format!("Проверьте поля: {server_msg}"),
        _ if server_msg.is_empty() => format!("Ошибка сервера ({status})."),
        _ => format!("Ошибка сервера: {server_msg}"),
    };
    ApiError { code, message, detail: server_msg }
}

#[derive(Clone)]
pub struct Api {
    http: reqwest::Client,
    /// Для долгих ответов (поток событий): без общего таймаута, но с таймаутом чтения.
    stream_http: reqwest::Client,
    base: String,
    token: Option<String>,
}

/// Поток событий SSE: сервер шлёт пинг каждые 15 с — тишина дольше значит обрыв.
const STREAM_READ_TIMEOUT: Duration = Duration::from_secs(40);
/// Загрузка картинки (до 8 МБ на медленном канале).
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(180);
/// Файл до 50 МБ на медленном канале.
const FILE_UPLOAD_TIMEOUT: Duration = Duration::from_secs(900);

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Api").field("base", &self.base).field("authorized", &self.token.is_some()).finish()
    }
}

/// Значение для строки запроса: всё, кроме букв, цифр и -._~, — в %XX.
fn urlenc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

impl Api {
    pub fn new(base: &str, token: Option<String>) -> Self {
        // имя компьютера — подпись сеанса в Настройки → Аккаунт
        let mut headers = reqwest::header::HeaderMap::new();
        if let Ok(v) = std::env::var("COMPUTERNAME").unwrap_or_default().parse() {
            headers.insert("x-murmur-device", v);
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(20))
            .default_headers(headers)
            .user_agent(concat!("Murmur/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest client");
        let stream_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .read_timeout(STREAM_READ_TIMEOUT)
            .user_agent(concat!("Murmur/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest client");
        Self { http, stream_http, base: base.trim_end_matches('/').to_string(), token }
    }

    pub fn with_token(&self, token: Option<String>) -> Self {
        Self { http: self.http.clone(), stream_http: self.stream_http.clone(), base: self.base.clone(), token }
    }

    /// Адрес сервера без «/» на конце.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// Последняя выпущенная версия клиента; `None` — сервер ещё ничего не выпускал (404).
    pub async fn latest_release(&self) -> ApiResult<Option<proto::ReleaseInfo>> {
        let resp = self.request(Method::GET, "/version").send().await.map_err(ApiError::network)?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Self::decode(resp).await.map(Some)
    }

    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let req = self.http.request(method, format!("{}{}", self.base, path));
        match &self.token {
            Some(t) => req.bearer_auth(t),
            None => req,
        }
    }

    async fn call<B: Serialize, T: DeserializeOwned>(&self, method: Method, path: &str, body: Option<&B>) -> ApiResult<T> {
        let mut req = self.request(method, path);
        if let Some(b) = body {
            req = req.json(b);
        }
        Self::decode(req.send().await.map_err(ApiError::network)?).await
    }

    async fn decode<T: DeserializeOwned>(resp: reqwest::Response) -> ApiResult<T> {
        let status = resp.status();
        let bad = |e: &dyn std::fmt::Display| ApiError {
            code: "decode".into(),
            message: format!("Непонятный ответ сервера: {e}"),
            detail: String::new(),
        };
        if status == StatusCode::NO_CONTENT {
            serde_json::from_value(serde_json::Value::Null).map_err(|e| bad(&e))
        } else if status.is_success() {
            resp.json::<T>().await.map_err(|e| bad(&e))
        } else {
            let body = resp.json::<ErrorBody>().await.ok();
            Err(humanize(status, body))
        }
    }

    /// Жив ли сервер (экран входа).
    pub async fn health(&self) -> ApiResult<proto::HealthResponse> {
        self.call(Method::GET, "/health", None::<&()>).await
    }

    pub async fn login(&self, name: &str, password: &str) -> ApiResult<AuthResponse> {
        let body = LoginRequest { name: name.to_string(), password: password.to_string() };
        self.call(Method::POST, "/auth/login", Some(&body)).await
    }

    pub async fn register(&self, invite_code: &str, name: &str, password: &str) -> ApiResult<AuthResponse> {
        let body = RegisterRequest { invite_code: invite_code.to_string(), name: name.to_string(), password: password.to_string() };
        self.call(Method::POST, "/auth/register", Some(&body)).await
    }

    pub async fn logout(&self) -> ApiResult<()> {
        self.call::<(), _>(Method::POST, "/auth/logout", None).await
    }

    /// «Выйти везде»: закрывает все сеансы этого человека, включая текущий.
    pub async fn logout_all(&self) -> ApiResult<()> {
        self.call::<(), _>(Method::POST, "/auth/logout-all", None).await
    }

    /// GIF: поиск (пустой запрос — популярное) через наш сервер.
    pub async fn gifs(&self, q: &str, page: u32) -> ApiResult<proto::GifPage> {
        let req = self.request(Method::GET, &format!("/gifs/search?q={}&page={page}", urlenc(q)));
        Self::decode(req.send().await.map_err(ApiError::network)?).await
    }

    /// Файл GIF-сервиса (превью, выбранная гифка) — только через наш сервер.
    pub async fn gif_media(&self, url: &str) -> ApiResult<Vec<u8>> {
        let resp = self.request(Method::GET, &format!("/gifs/media?u={}", urlenc(url))).send().await.map_err(ApiError::network)?;
        let status = resp.status();
        if !status.is_success() {
            return Err(humanize(status, resp.json::<ErrorBody>().await.ok()));
        }
        resp.bytes().await.map(|b| b.to_vec()).map_err(ApiError::network)
    }

    /// Мои сеансы входа.
    pub async fn sessions(&self) -> ApiResult<Vec<proto::SessionInfo>> {
        self.call::<(), _>(Method::GET, "/auth/sessions", None).await
    }

    /// Завершить другой сеанс.
    pub async fn revoke_session(&self, id: &str) -> ApiResult<()> {
        self.call::<(), _>(Method::DELETE, &format!("/auth/sessions/{id}"), None).await
    }

    /// Смена пароля; остальные сеансы закрываются.
    pub async fn change_password(&self, old: &str, new: &str) -> ApiResult<()> {
        let body = proto::ChangePasswordRequest { old_password: old.to_string(), new_password: new.to_string() };
        self.call(Method::POST, "/auth/password", Some(&body)).await
    }

    /// Удалить аккаунт (по паролю).
    pub async fn delete_account(&self, password: &str) -> ApiResult<()> {
        let body = proto::DeleteAccountRequest { password: password.to_string() };
        self.call(Method::POST, "/auth/delete", Some(&body)).await
    }

    pub async fn me(&self) -> ApiResult<User> {
        self.call::<(), _>(Method::GET, "/me", None).await
    }

    pub async fn join(&self, channel_id: i64) -> ApiResult<JoinResponse> {
        self.call::<(), _>(Method::POST, &format!("/channels/{channel_id}/join"), None).await
    }

    pub async fn messages(&self, channel_id: i64, before: Option<i64>, after: Option<i64>) -> ApiResult<Vec<Message>> {
        let mut path = format!("/channels/{channel_id}/messages?limit={}", proto::limits::HISTORY_PAGE);
        if let Some(b) = before {
            path.push_str(&format!("&before={b}"));
        }
        if let Some(a) = after {
            path.push_str(&format!("&after={a}"));
        }
        self.call::<(), _>(Method::GET, &path, None).await
    }

    /// Сообщение `id` и до `HISTORY_PAGE / 2` сообщений с каждой стороны. Его нет — 404.
    pub async fn messages_around(&self, channel_id: i64, id: i64) -> ApiResult<Vec<Message>> {
        let path = format!("/channels/{channel_id}/messages?limit={}&around={id}", proto::limits::HISTORY_PAGE);
        self.call::<(), _>(Method::GET, &path, None).await
    }

    pub async fn search_server(&self, server_id: i64, params: &SearchParams) -> ApiResult<proto::SearchResults> {
        self.search(&format!("/servers/{server_id}/search"), params, params.channel).await
    }

    pub async fn search_dm(&self, channel_id: i64, params: &SearchParams) -> ApiResult<proto::SearchResults> {
        self.search(&format!("/dms/{channel_id}/search"), params, None).await
    }

    async fn search(&self, path: &str, params: &SearchParams, channel: Option<i64>) -> ApiResult<proto::SearchResults> {
        let query = params.query(channel).into_iter().map(|(key, value)| format!("{key}={}", urlenc(&value)))
            .collect::<Vec<_>>().join("&");
        let resp = self.request(Method::GET, &format!("{path}?{query}")).send().await.map_err(ApiError::network)?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Err(humanize(StatusCode::NOT_FOUND, None));
        }
        Self::decode(resp).await
    }

    pub async fn send_message(&self, channel_id: i64, req: &SendMessageRequest) -> ApiResult<Message> {
        self.call(Method::POST, &format!("/channels/{channel_id}/messages"), Some(req)).await
    }

    /// Загрузить картинку (тело — файл как есть). Id вложения указывается при отправке сообщения.
    /// Вложение: картинка (`file` = false — сервер проверит и пережмёт) или файл любого формата.
    pub async fn upload(&self, bytes: Vec<u8>, name: &str, file: bool) -> ApiResult<Attachment> {
        let path = if file {
            format!("/uploads?file=1&name={}", path_segment(name))
        } else if !name.is_empty() {
            format!("/uploads?name={}", path_segment(name))
        } else {
            "/uploads".to_string()
        };
        let req = self
            .request(Method::POST, &path)
            .timeout(if file { FILE_UPLOAD_TIMEOUT } else { UPLOAD_TIMEOUT })
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(bytes);
        Self::decode(req.send().await.map_err(ApiError::network)?).await
    }

    /// Файл вложения.
    pub async fn attachment(&self, id: i64) -> ApiResult<Vec<u8>> {
        // файл может быть до 50 МБ — общего таймаута 20 с не хватит
        let resp = self.request(Method::GET, &format!("/attachments/{id}")).timeout(FILE_UPLOAD_TIMEOUT).send().await.map_err(ApiError::network)?;
        let status = resp.status();
        if !status.is_success() {
            return Err(humanize(status, resp.json::<ErrorBody>().await.ok()));
        }
        Ok(resp.bytes().await.map_err(ApiError::network)?.to_vec())
    }

    pub async fn servers(&self) -> ApiResult<Vec<proto::Server>> {
        self.call::<(), _>(Method::GET, "/servers", None).await
    }

    pub async fn members(&self, server_id: i64) -> ApiResult<Vec<proto::Member>> {
        self.call::<(), _>(Method::GET, &format!("/servers/{server_id}/members"), None).await
    }

    /// Отображаемое имя (пустая строка — сбросить на логин).
    pub async fn update_me(&self, display_name: &str) -> ApiResult<User> {
        let body = proto::UpdateMeRequest { display_name: Some(display_name.to_string()), dm_from_servers: None, ..Default::default() };
        self.call(Method::PATCH, "/me", Some(&body)).await
    }

    /// Кто может писать мне в ЛС: true — и люди с общих серверов.
    pub async fn set_dm_from_servers(&self, open: bool) -> ApiResult<User> {
        let body = proto::UpdateMeRequest { display_name: None, dm_from_servers: Some(open), ..Default::default() };
        self.call(Method::PATCH, "/me", Some(&body)).await
    }

    /// «О себе» и свой статус (None — не менять, пустая строка — убрать).
    pub async fn update_profile(&self, about: Option<String>, status: Option<String>) -> ApiResult<User> {
        let body = proto::UpdateMeRequest { about, status, ..Default::default() };
        self.call(Method::PATCH, "/me", Some(&body)).await
    }

    /// Во что играю (None — ни во что).
    pub async fn set_activity(&self, game: Option<String>, since: Option<i64>) -> ApiResult<()> {
        self.call(Method::PUT, "/me/activity", Some(&proto::SetActivityRequest { game, since })).await
    }

    /// Карточка профиля.
    pub async fn user_profile(&self, id: i64) -> ApiResult<proto::UserProfile> {
        self.call::<(), _>(Method::GET, &format!("/users/{id}"), None).await
    }

    /// Позвать человека в голосовой канал.
    pub async fn summon(&self, channel_id: i64, user_id: i64) -> ApiResult<()> {
        self.call(Method::POST, &format!("/channels/{channel_id}/summon"), Some(&proto::SummonRequest { user_id })).await
    }

    /// Мои диалоги (ЛС), свежие сверху.
    pub async fn dms(&self) -> ApiResult<Vec<proto::DmChannel>> {
        self.call::<(), _>(Method::GET, "/dms", None).await
    }

    /// Открыть диалог с человеком (или найти существующий).
    pub async fn open_dm(&self, user_id: i64) -> ApiResult<proto::DmChannel> {
        self.call(Method::POST, "/dms", Some(&proto::OpenDmRequest { user_id })).await
    }

    /// Позвонить в ЛС или ответить на звонок — токен комнаты звонка.
    pub async fn dm_call(&self, channel_id: i64) -> ApiResult<JoinResponse> {
        self.call::<(), _>(Method::POST, &format!("/dms/{channel_id}/call"), None).await
    }

    /// Начать групповой звонок: позвать друзей.
    pub async fn group_create(&self, user_ids: Vec<i64>) -> ApiResult<proto::GroupCallJoin> {
        self.call(Method::POST, "/calls", Some(&proto::CallInviteRequest { user_ids })).await
    }

    /// Войти в групповой звонок (ответить) — токен комнаты.
    pub async fn group_join(&self, id: i64) -> ApiResult<proto::GroupCallJoin> {
        self.call::<(), _>(Method::POST, &format!("/calls/{id}/join"), None).await
    }

    /// Позвать ещё друзей в идущий групповой звонок.
    pub async fn group_invite(&self, id: i64, user_ids: Vec<i64>) -> ApiResult<()> {
        self.call(Method::POST, &format!("/calls/{id}/invite"), Some(&proto::CallInviteRequest { user_ids })).await
    }

    /// Групповой звонок: отклонить или выйти.
    pub async fn group_hang_up(&self, id: i64) -> ApiResult<()> {
        self.call::<(), _>(Method::DELETE, &format!("/calls/{id}"), None).await
    }

    /// Групповые звонки, в которые меня звали и которые ещё идут.
    pub async fn group_calls(&self) -> ApiResult<Vec<proto::GroupCall>> {
        self.call::<(), _>(Method::GET, "/calls", None).await
    }

    /// Положить трубку: отменить, отклонить или выйти из звонка.
    pub async fn dm_hang_up(&self, channel_id: i64) -> ApiResult<()> {
        self.call::<(), _>(Method::DELETE, &format!("/dms/{channel_id}/call"), None).await
    }

    /// Каналы с непрочитанными сообщениями.
    pub async fn unread(&self) -> ApiResult<Vec<proto::UnreadChannel>> {
        self.call::<(), _>(Method::GET, "/unread", None).await
    }

    pub async fn get_notify_settings(&self) -> ApiResult<Option<Vec<proto::NotifySetting>>> {
        let resp = self.request(Method::GET, "/notify-settings").send().await.map_err(ApiError::network)?;
        if resp.status() == StatusCode::NOT_FOUND {
            return notify_settings_404(&resp.bytes().await.map_err(ApiError::network)?);
        }
        Self::decode(resp).await.map(Some)
    }

    pub async fn put_notify_setting(&self, setting: &proto::NotifySetting) -> ApiResult<()> {
        self.call(Method::PUT, "/notify-settings", Some(setting)).await
    }

    /// Канал прочитан до сообщения включительно.
    pub async fn mark_read(&self, channel_id: i64, message_id: i64) -> ApiResult<()> {
        self.call(Method::POST, &format!("/channels/{channel_id}/read"), Some(&proto::ReadRequest { message_id })).await
    }

    pub async fn put_avatar(&self, bytes: Vec<u8>) -> ApiResult<User> {
        let req = self
            .request(Method::PUT, "/me/avatar")
            .timeout(UPLOAD_TIMEOUT)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(bytes);
        Self::decode(req.send().await.map_err(ApiError::network)?).await
    }

    pub async fn friends(&self) -> ApiResult<proto::FriendsList> {
        self.call::<(), _>(Method::GET, "/friends", None).await
    }

    /// Заявка в друзья по логину (встречная заявка — сразу дружба).
    pub async fn add_friend(&self, name: &str) -> ApiResult<proto::FriendsList> {
        self.call(Method::POST, "/friends/requests", Some(&proto::AddFriendRequest { name: name.to_string() })).await
    }

    pub async fn accept_friend(&self, id: i64) -> ApiResult<proto::FriendsList> {
        self.call::<(), _>(Method::POST, &format!("/friends/{id}/accept"), None).await
    }

    /// Поставить/убрать свою реакцию на сообщение.
    /// Удалить сообщение (своё или, с правом, чужое).
    pub async fn delete_message(&self, message_id: i64) -> ApiResult<()> {
        self.call::<(), _>(Method::DELETE, &format!("/messages/{message_id}"), None).await
    }

    /// Изменить текст своего сообщения.
    pub async fn edit_message(&self, message_id: i64, content: String) -> ApiResult<proto::Message> {
        self.call(Method::PATCH, &format!("/messages/{message_id}"), Some(&proto::EditMessageRequest { content })).await
    }

    pub async fn react(&self, message_id: i64, name: &str, on: bool) -> ApiResult<()> {
        let m = if on { Method::PUT } else { Method::DELETE };
        self.call::<(), _>(m, &format!("/messages/{message_id}/reactions/{}", path_segment(name)), None).await
    }

    /// Удалить из друзей / отклонить / отменить заявку.
    pub async fn remove_friend(&self, id: i64) -> ApiResult<()> {
        self.call::<(), _>(Method::DELETE, &format!("/friends/{id}"), None).await
    }

    pub async fn delete_avatar(&self) -> ApiResult<User> {
        self.call::<(), _>(Method::DELETE, "/me/avatar", None).await
    }

    /// Свой баннер: 960×384 (PNG или GIF).
    pub async fn put_banner(&self, bytes: Vec<u8>) -> ApiResult<User> {
        let req = self
            .request(Method::PUT, "/me/banner")
            .timeout(UPLOAD_TIMEOUT)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(bytes);
        Self::decode(req.send().await.map_err(ApiError::network)?).await
    }

    pub async fn delete_banner(&self) -> ApiResult<User> {
        self.call::<(), _>(Method::DELETE, "/me/banner", None).await
    }

    /// Картинка профиля/сервера по ключу.
    pub async fn image(&self, key: &str) -> ApiResult<Vec<u8>> {
        let resp = self.request(Method::GET, &format!("/images/{key}")).send().await.map_err(ApiError::network)?;
        let status = resp.status();
        if !status.is_success() {
            return Err(humanize(status, resp.json::<ErrorBody>().await.ok()));
        }
        Ok(resp.bytes().await.map_err(ApiError::network)?.to_vec())
    }

    /// Открыть поток событий `GET /events` (SSE). Данные читать `Response::chunk()`.
    pub async fn events(&self) -> ApiResult<reqwest::Response> {
        let mut req = self
            .stream_http
            .get(format!("{}/events", self.base))
            .header(reqwest::header::ACCEPT, "text/event-stream");
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await.map_err(ApiError::network)?;
        let status = resp.status();
        if status.is_success() {
            Ok(resp)
        } else {
            Err(humanize(status, resp.json::<ErrorBody>().await.ok()))
        }
    }
}

/// Фаза 9.1: серверы, роли, приглашения, каналы и категории.
impl Api {
    async fn put_image<T: DeserializeOwned>(&self, path: &str, bytes: Vec<u8>) -> ApiResult<T> {
        let req = self
            .request(Method::PUT, path)
            .timeout(UPLOAD_TIMEOUT)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(bytes);
        Self::decode(req.send().await.map_err(ApiError::network)?).await
    }

    pub async fn create_server(&self, name: &str) -> ApiResult<Server> {
        self.call(Method::POST, "/servers", Some(&proto::CreateServerRequest { name: name.to_string() })).await
    }

    /// Профиль сервера: описание, узор баннера, цвет (None — не менять, пустая строка — по умолчанию).
    pub async fn update_server_profile(&self, id: i64, body: proto::UpdateServerRequest) -> ApiResult<Server> {
        self.call(Method::PATCH, &format!("/servers/{id}"), Some(&body)).await
    }

    pub async fn put_server_banner(&self, id: i64, bytes: Vec<u8>) -> ApiResult<Server> {
        self.put_image(&format!("/servers/{id}/banner"), bytes).await
    }

    pub async fn delete_server_banner(&self, id: i64) -> ApiResult<Server> {
        self.call::<(), _>(Method::DELETE, &format!("/servers/{id}/banner"), None).await
    }

    pub async fn put_server_icon(&self, id: i64, bytes: Vec<u8>) -> ApiResult<Server> {
        self.put_image(&format!("/servers/{id}/icon"), bytes).await
    }

    pub async fn delete_server_icon(&self, id: i64) -> ApiResult<Server> {
        self.call::<(), _>(Method::DELETE, &format!("/servers/{id}/icon"), None).await
    }

    pub async fn delete_server(&self, id: i64) -> ApiResult<()> {
        self.call::<(), _>(Method::DELETE, &format!("/servers/{id}"), None).await
    }

    pub async fn transfer(&self, id: i64, user_id: i64) -> ApiResult<Server> {
        self.call(Method::POST, &format!("/servers/{id}/transfer"), Some(&proto::TransferRequest { user_id })).await
    }

    pub async fn leave(&self, id: i64) -> ApiResult<()> {
        self.call::<(), _>(Method::DELETE, &format!("/servers/{id}/members/@me"), None).await
    }

    pub async fn create_role(&self, id: i64, name: &str) -> ApiResult<proto::Role> {
        self.call(Method::POST, &format!("/servers/{id}/roles"), Some(&proto::CreateRoleRequest { name: name.to_string() })).await
    }

    pub async fn update_role(&self, id: i64, rid: i64, req: &proto::UpdateRoleRequest) -> ApiResult<proto::Role> {
        self.call(Method::PATCH, &format!("/servers/{id}/roles/{rid}"), Some(req)).await
    }

    pub async fn delete_role(&self, id: i64, rid: i64) -> ApiResult<()> {
        self.call::<(), _>(Method::DELETE, &format!("/servers/{id}/roles/{rid}"), None).await
    }

    /// Порядок ролей сверху вниз (без @everyone); в ответе — все роли сервера.
    pub async fn reorder_roles(&self, id: i64, role_ids: Vec<i64>) -> ApiResult<Vec<proto::Role>> {
        self.call(Method::PUT, &format!("/servers/{id}/roles/order"), Some(&proto::RolesOrderRequest { role_ids })).await
    }

    /// Полный набор ролей человека (без @everyone).
    pub async fn set_member_roles(&self, id: i64, user_id: i64, role_ids: Vec<i64>) -> ApiResult<Member> {
        self.call(Method::PUT, &format!("/servers/{id}/members/{user_id}/roles"), Some(&proto::SetMemberRolesRequest { role_ids })).await
    }

    /// Гифка из поиска → вложение на сервере (сервер сам скачивает и проверяет файл).
    pub async fn gif_attach(&self, url: &str) -> ApiResult<Attachment> {
        self.call(Method::POST, "/gifs/attach", Some(&proto::GifAttachRequest { url: url.to_string() })).await
    }

    pub async fn kick(&self, id: i64, user_id: i64) -> ApiResult<()> {
        self.call::<(), _>(Method::DELETE, &format!("/servers/{id}/members/{user_id}"), None).await
    }

    pub async fn disconnect(&self, id: i64, user_id: i64) -> ApiResult<()> {
        self.call::<(), _>(Method::POST, &format!("/servers/{id}/members/{user_id}/disconnect"), None).await
    }

    pub async fn ban(&self, id: i64, user_id: i64, reason: Option<String>) -> ApiResult<()> {
        self.call(Method::POST, &format!("/servers/{id}/bans"), Some(&proto::BanRequest { user_id, reason })).await
    }

    pub async fn unban(&self, id: i64, user_id: i64) -> ApiResult<()> {
        self.call::<(), _>(Method::DELETE, &format!("/servers/{id}/bans/{user_id}"), None).await
    }

    pub async fn bans(&self, id: i64) -> ApiResult<Vec<Ban>> {
        self.call::<(), _>(Method::GET, &format!("/servers/{id}/bans"), None).await
    }

    /// Куда зовёт приглашение (без входа).
    pub async fn invite_preview(&self, code: &str) -> ApiResult<InvitePreview> {
        self.call::<(), _>(Method::GET, &format!("/invites/{}", normalize_invite(code)), None).await
    }

    pub async fn join_invite(&self, code: &str) -> ApiResult<Server> {
        self.call::<(), _>(Method::POST, &format!("/invites/{}/join", normalize_invite(code)), None).await
    }

    pub async fn revoke_invite(&self, code: &str) -> ApiResult<()> {
        self.call::<(), _>(Method::DELETE, &format!("/invites/{}", normalize_invite(code)), None).await
    }

    pub async fn server_invites(&self, id: i64) -> ApiResult<Vec<Invite>> {
        self.call::<(), _>(Method::GET, &format!("/servers/{id}/invites"), None).await
    }

    pub async fn create_server_invite(&self, id: i64, uses: u32, expires_in_hours: u32) -> ApiResult<Invite> {
        let body = CreateInviteRequest { uses: Some(uses), expires_in_hours: Some(expires_in_hours) };
        self.call(Method::POST, &format!("/servers/{id}/invites"), Some(&body)).await
    }

    pub async fn layout(&self, server: i64) -> ApiResult<ChannelLayout> {
        self.call::<(), _>(Method::GET, &format!("/servers/{server}/channels"), None).await
    }

    pub async fn create_channel(&self, server: i64, req: &proto::CreateChannelRequest) -> ApiResult<Channel> {
        self.call(Method::POST, &format!("/servers/{server}/channels"), Some(req)).await
    }

    pub async fn update_channel(&self, id: i64, req: &proto::UpdateChannelRequest) -> ApiResult<Channel> {
        self.call(Method::PATCH, &format!("/channels/{id}"), Some(req)).await
    }

    pub async fn delete_channel(&self, id: i64) -> ApiResult<()> {
        self.call::<(), _>(Method::DELETE, &format!("/channels/{id}"), None).await
    }

    pub async fn create_category(&self, server: i64, body: &proto::CategoryRequest) -> ApiResult<Category> {
        self.call(Method::POST, &format!("/servers/{server}/categories"), Some(body)).await
    }

    pub async fn rename_category(&self, id: i64, name: &str) -> ApiResult<ChannelLayout> {
        let body = proto::CategoryRequest { name: name.to_string(), private: false };
        self.call(Method::PATCH, &format!("/categories/{id}"), Some(&body)).await
    }

    pub async fn delete_category(&self, id: i64) -> ApiResult<()> {
        self.call::<(), _>(Method::DELETE, &format!("/categories/{id}"), None).await
    }

    pub async fn put_layout(&self, server: i64, req: &proto::LayoutRequest) -> ApiResult<ChannelLayout> {
        self.call(Method::PUT, &format!("/servers/{server}/layout"), Some(req)).await
    }

    /// Кто сейчас в голосовых каналах сервера.
    pub async fn voice(&self, server: i64) -> ApiResult<Vec<VoiceRoster>> {
        self.call::<(), _>(Method::GET, &format!("/servers/{server}/voice"), None).await
    }
}

/// Чьи права настраиваются: канала или категории.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessObject {
    Channel(i64),
    Category(i64),
}

impl AccessObject {
    fn path(self) -> String {
        match self {
            Self::Channel(id) => format!("/channels/{id}"),
            Self::Category(id) => format!("/categories/{id}"),
        }
    }
}

fn target_path(obj: AccessObject, target: AccessTarget) -> String {
    match target {
        AccessTarget::Role(id) => format!("{}/access/role/{id}", obj.path()),
        AccessTarget::User(id) => format!("{}/access/user/{id}", obj.path()),
    }
}

/// Права каналов и категорий (роли, этап 2). Все изменения возвращают новое состояние.
impl Api {
    pub async fn access(&self, obj: AccessObject) -> ApiResult<AccessInfo> {
        self.call::<(), _>(Method::GET, &format!("{}/access", obj.path()), None).await
    }

    /// Меняются только указанные биты.
    pub async fn patch_access(&self, obj: AccessObject, target: AccessTarget, patch: &AccessPatch) -> ApiResult<AccessInfo> {
        self.call(Method::PATCH, &target_path(obj, target), Some(patch)).await
    }

    /// Убрать роль или человека из точных настроек.
    pub async fn delete_access(&self, obj: AccessObject, target: AccessTarget) -> ApiResult<AccessInfo> {
        self.call::<(), _>(Method::DELETE, &target_path(obj, target), None).await
    }

    /// Переключатель «Закрытый канал» / «Закрытая категория».
    pub async fn set_private(&self, obj: AccessObject, private: bool) -> ApiResult<AccessInfo> {
        self.call(Method::PUT, &format!("{}/private", obj.path()), Some(&proto::PrivateRequest { private })).await
    }

    /// Заменить права канала правами его категории и снова связать их.
    pub async fn sync_access(&self, channel: i64) -> ApiResult<AccessInfo> {
        self.call::<(), _>(Method::POST, &format!("/channels/{channel}/access/sync"), None).await
    }

    /// Кто видит канал (id участников).
    pub async fn viewers(&self, channel: i64) -> ApiResult<Vec<i64>> {
        self.call::<(), _>(Method::GET, &format!("/channels/{channel}/viewers"), None).await
    }
}

/// Нормализует код приглашения: только буквы/цифры в верхнем регистре, максимум 12 знаков.
pub fn normalize_invite(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).take(12).collect()
}

/// Код из того, что вставили: сам код или ссылка (берём хвост после последнего «/», без ?query и #).
pub fn invite_from_input(raw: &str) -> String {
    let s = raw.trim();
    let s = s.split(['?', '#']).next().unwrap_or(s).trim_end_matches('/');
    normalize_invite(s.rsplit('/').next().unwrap_or(s))
}

/// `K7PMQ4XXYYZZ` → `K7PM-Q4XX-YYZZ`.
pub fn format_invite(norm: &str) -> String {
    norm.as_bytes().chunks(4).map(|c| std::str::from_utf8(c).unwrap_or("")).collect::<Vec<_>>().join("-")
}

#[cfg(test)]
mod tests {
    #[test]
    fn invite_from_link_or_code() {
        use super::invite_from_input as f;
        assert_eq!(f("k7pm-q4xx-yyzz"), "K7PMQ4XXYYZZ");
        assert_eq!(f(" https://murmurchat.ru/i/K7PM-Q4XX-YYZZ/ "), "K7PMQ4XXYYZZ");
        assert_eq!(f("https://murmurchat.ru/invite/K7PMQ4XXYYZZ?from=tg#x"), "K7PMQ4XXYYZZ");
    }

    use super::*;

    #[test]
    fn notify_settings_only_non_json_404_means_old_server() {
        assert!(notify_settings_404(b"").unwrap().is_none());
        assert!(notify_settings_404(b"Not Found").unwrap().is_none());
        assert!(notify_settings_404(b"{}").is_err());
        assert_eq!(notify_settings_404(br#"{"error":"not_found","message":"missing"}"#).unwrap_err().code, "not_found");
    }

    #[test]
    fn invite_normalization() {
        assert_eq!(normalize_invite(" k7pm-q4xx-yyzz "), "K7PMQ4XXYYZZ");
        assert_eq!(normalize_invite("k7pm q4xx yyzz extra"), "K7PMQ4XXYYZZ");
        assert_eq!(format_invite("K7PMQ4XXYYZZ"), "K7PM-Q4XX-YYZZ");
        assert_eq!(format_invite("K7PMQ"), "K7PM-Q");
    }

    #[test]
    fn access_paths() {
        assert_eq!(AccessObject::Channel(5).path(), "/channels/5");
        assert_eq!(AccessObject::Category(6).path(), "/categories/6");
        assert_eq!(target_path(AccessObject::Channel(5), AccessTarget::Role(7)), "/channels/5/access/role/7");
        assert_eq!(target_path(AccessObject::Category(6), AccessTarget::User(8)), "/categories/6/access/user/8");
    }

    #[test]
    fn explain_prefers_backend_reason() {
        let text = |status, error: &str, message: &str| humanize(status, Some(ErrorBody { error: error.into(), message: message.into() })).explain();
        assert_eq!(text(StatusCode::FORBIDDEN, "forbidden", "у этого человека нет доступа к каналу"), "У этого человека нет доступа к каналу");
        assert_eq!(text(StatusCode::FORBIDDEN, "forbidden", ""), "Недостаточно прав.");
        assert_eq!(text(StatusCode::UNPROCESSABLE_ENTITY, "validation", "название: от 1 до 32 символов"), "Название: от 1 до 32 символов");
        // остальные коды — общий текст: их сообщения не для людей
        assert_eq!(text(StatusCode::NOT_FOUND, "not_found", "не найдено здесь"), "Не найдено.");
        assert_eq!(humanize(StatusCode::FORBIDDEN, None).explain(), "Ошибка сервера (403 Forbidden).");
    }

    #[test]
    fn humanize_known_codes() {
        let e = humanize(StatusCode::CONFLICT, Some(ErrorBody { error: "name_taken".into(), message: "x".into() }));
        assert!(e.message.contains("не потрачено"));
        let e = humanize(StatusCode::BAD_GATEWAY, None);
        assert_eq!(e.code, "http_502");
    }
}

/// Кусок пути URL: всё, кроме [A-Za-z0-9_.-], — %XX (эмодзи-реакции вроде #️⃣ содержат «#»).
fn path_segment(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"_.-".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

#[cfg(test)]
mod path_tests {
    #[test]
    fn path_segment_escapes() {
        assert_eq!(super::path_segment("fire"), "fire");
        assert_eq!(super::path_segment("+1"), "%2B1");
        assert_eq!(super::path_segment("#\u{FE0F}\u{20E3}"), "%23%EF%B8%8F%E2%83%A3");
    }
}

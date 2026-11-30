//! Кто сейчас в голосовых каналах: вебхуки LiveKit + сверка через RoomService.
//! Комната голосового канала — `srv-{server}-ch-{channel}`; identity участника — id пользователя.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    future::Future,
    pin::Pin,
    sync::Mutex,
};

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
};
use livekit_api::{
    access_token::TokenVerifier,
    services::room::{RoomClient, UpdateParticipantOptions},
    webhooks::WebhookReceiver,
};
use proto::{VoiceRoster, perm};

use crate::{
    AppState,
    access::{self, Access, Object},
    error::{AppError, AppResult},
    extract::AuthUser,
};

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// Комнаты и identity участников в них.
pub type RoomListing = Vec<(String, Vec<String>)>;

/// Комнаты LiveKit (RoomService). В тестах — мок.
pub trait Rooms: Send + Sync {
    /// Все комнаты и identity участников в них.
    fn list(&self) -> BoxFut<'_, anyhow::Result<RoomListing>>;
    /// Выкинуть участника из комнаты.
    fn remove<'a>(&'a self, room: &'a str, identity: &'a str) -> BoxFut<'a, anyhow::Result<()>>;
    /// Заменить, что участнику можно публиковать (`sources_for`); пусто — только слушать.
    fn set_sources<'a>(&'a self, room: &'a str, identity: &'a str, sources: &'a [&'static str]) -> BoxFut<'a, anyhow::Result<()>>;
}

/// Без LiveKit (по умолчанию до настройки): ничего не знает и никого не выкидывает.
pub struct NoRooms;

impl Rooms for NoRooms {
    fn list(&self) -> BoxFut<'_, anyhow::Result<RoomListing>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn remove<'a>(&'a self, _room: &'a str, _identity: &'a str) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn set_sources<'a>(&'a self, _room: &'a str, _identity: &'a str, _sources: &'a [&'static str]) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// Что можно публиковать в голосе при этих правах (имена источников LiveKit).
pub fn sources_for(perms: u32) -> Vec<&'static str> {
    let mut v = Vec::new();
    if proto::perm::has(perms, proto::perm::SPEAK) {
        v.push("microphone");
    }
    if proto::perm::has(perms, proto::perm::CAMERA) {
        v.push("camera");
    }
    if proto::perm::has(perms, proto::perm::STREAM) {
        v.extend(["screen_share", "screen_share_audio"]);
    }
    v
}

/// Имя комнаты голосового канала.
pub fn room_name(server_id: i64, channel_id: i64) -> String {
    format!("srv-{server_id}-ch-{channel_id}")
}

/// `srv-3-ch-7` → (3, 7). Чужие и старые (`ch-7`) имена — None.
pub fn parse_room(name: &str) -> Option<(i64, i64)> {
    let rest = name.strip_prefix("srv-")?;
    let (s, c) = rest.split_once("-ch-")?;
    Some((s.parse().ok()?, c.parse().ok()?))
}

/// Наша комната: голосовой канал сервера или звонок в ЛС.
pub fn is_ours(name: &str) -> bool {
    parse_room(name).is_some() || crate::dm::parse_dm_room(name).is_some() || crate::groupcalls::parse_room(name).is_some()
}

/// Присутствие: комната → (user id → sid участника LiveKit; "" — неизвестен, после сверки).
#[derive(Default)]
pub struct Presence {
    rooms: Mutex<HashMap<String, BTreeMap<i64, String>>>,
    /// Кому не удалось применить права: (комната, человек). Повторит сверка.
    unapplied: Mutex<HashSet<(String, i64)>>,
}

impl Presence {
    pub fn roster(&self, room: &str) -> Vec<i64> {
        self.rooms.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(room).map(|s| s.keys().copied().collect()).unwrap_or_default()
    }

    /// Все непустые голосовые каналы сервера.
    pub fn of_server(&self, server_id: i64) -> Vec<VoiceRoster> {
        let rooms = self.rooms.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut v: Vec<VoiceRoster> = rooms
            .iter()
            .filter_map(|(room, ids)| {
                let (s, c) = parse_room(room)?;
                (s == server_id && !ids.is_empty()).then(|| VoiceRoster { channel_id: c, user_ids: ids.keys().copied().collect() })
            })
            .collect();
        v.sort_by_key(|r| r.channel_id);
        v
    }

    /// Кто в каких голосовых комнатах сервера: (комната, канал, человек).
    pub(crate) fn people_of(&self, server_id: i64) -> Vec<(String, i64, i64)> {
        self.of_server(server_id)
            .into_iter()
            .flat_map(|r| r.user_ids.into_iter().map(move |uid| (room_name(server_id, r.channel_id), r.channel_id, uid)))
            .collect()
    }

    /// Комнаты сервера, где сейчас этот человек.
    pub fn rooms_of(&self, server_id: i64, user_id: i64) -> Vec<String> {
        self.rooms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(room, ids)| parse_room(room).is_some_and(|(s, _)| s == server_id) && ids.contains_key(&user_id))
            .map(|(r, _)| r.clone())
            .collect()
    }

    fn unapplied(&self) -> std::sync::MutexGuard<'_, HashSet<(String, i64)>> {
        self.unapplied.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Изменить состав комнаты; true — если поменялся список людей.
    fn update(&self, room: &str, f: impl FnOnce(&mut BTreeMap<i64, String>)) -> bool {
        let mut rooms = self.rooms.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let set = rooms.entry(room.to_string()).or_default();
        let before: Vec<i64> = set.keys().copied().collect();
        f(set);
        let changed = set.keys().copied().ne(before.iter().copied());
        if set.is_empty() {
            rooms.remove(room);
        }
        changed
    }
}

fn broadcast_roster(state: &AppState, room: &str) {
    if let Some(dm) = crate::dm::parse_dm_room(room) {
        crate::dm::room_changed(state, dm);
        return;
    }
    if let Some(call) = crate::groupcalls::parse_room(room) {
        crate::groupcalls::room_changed(state, call);
        return;
    }
    // Получатели читаются из базы, поэтому в фоне: к отправке берутся нынешние состав и видящие.
    if let Some((server_id, channel_id)) = parse_room(room)
        && let Ok(rt) = tokio::runtime::Handle::try_current()
    {
        let state = state.clone();
        rt.spawn(async move { access::publish_roster(&state, server_id, channel_id).await });
    }
}

/// Человек вошёл. Права в его токене могли устареть, а доступ — пропасть уже после проверки в вебхуке, поэтому в
/// комнатах серверов права перечитываются ещё раз: в очереди пересчётов сервера, в фоне и при каждом входе.
/// Состав для этого не важен: его могла как раз заменить сверка.
pub fn joined(state: &AppState, room: &str, user_id: i64, sid: &str) {
    if state.inner.presence.update(room, |s| {
        s.insert(user_id, sid.to_string());
    }) {
        broadcast_roster(state, room);
    }
    if let Some((server_id, channel_id)) = parse_room(room)
        && let Ok(rt) = tokio::runtime::Handle::try_current()
    {
        let (state, room) = (state.clone(), room.to_string());
        rt.spawn(async move {
            let lock = state.inner.voice_locks.of(server_id);
            let _turn = lock.lock().await;
            refresh_member(&state, server_id, &room, channel_id, user_id).await;
        });
    }
}

/// Вышел участник с этим sid. Если человек уже переподключился (другой sid) — он остаётся.
/// `sid = None` — убрать безусловно (кик).
pub fn left(state: &AppState, room: &str, user_id: i64, sid: Option<&str>) {
    if state.inner.presence.update(room, |s| {
        let same = match (s.get(&user_id), sid) {
            (Some(cur), Some(sid)) => cur.is_empty() || cur == sid,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if same {
            s.remove(&user_id);
        }
    }) {
        broadcast_roster(state, room);
    }
}

pub fn room_finished(state: &AppState, room: &str) {
    if state.inner.presence.update(room, |s| s.clear()) {
        broadcast_roster(state, room);
    }
}

/// Сверить присутствие со списком LiveKit (потерянные вебхуки, перезапуск бэкенда) и выкинуть из комнат серверов
/// всех, у кого нет доступа, — даже если состав не изменился (прошлый раз мог помешать сбой LiveKit или базы).
/// Тем, кому в прошлый раз не удалось применить права, — применить снова; остальным запросы не нужны.
pub async fn reconcile(state: &AppState) -> anyhow::Result<()> {
    // До списка: новая неудача запишется отдельно и дождётся следующей сверки. Кого в списке нет — тот вышел, он забыт.
    let retry = std::mem::take(&mut *state.inner.presence.unapplied());
    let listing = match state.inner.rooms.list().await {
        Ok(listing) => listing,
        Err(e) => {
            state.inner.presence.unapplied().extend(retry);
            return Err(e);
        }
    };
    let mut listed: BTreeMap<i64, Vec<(String, i64, i64)>> = BTreeMap::new();
    for (room, ids) in &listing {
        if let Some((server_id, channel_id)) = parse_room(room) {
            let people = ids.iter().filter_map(|i| i.parse().ok()).map(|uid| (room.clone(), channel_id, uid));
            listed.entry(server_id).or_default().extend(people);
        }
    }
    let changed: Vec<String> = {
        let mut rooms = state.inner.presence.rooms.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut fresh: HashMap<String, BTreeMap<i64, String>> = HashMap::new();
        for (room, ids) in listing {
            if !is_ours(&room) {
                continue;
            }
            let old = rooms.get(&room);
            let set: BTreeMap<i64, String> = ids
                .iter()
                .filter_map(|i| i.parse().ok())
                .map(|uid| (uid, old.and_then(|o| o.get(&uid)).cloned().unwrap_or_default()))
                .collect();
            if !set.is_empty() {
                fresh.insert(room, set);
            }
        }
        let ids_of = |m: Option<&BTreeMap<i64, String>>| m.map(|m| m.keys().copied().collect::<Vec<_>>()).unwrap_or_default();
        let mut keys: BTreeSet<String> = rooms.keys().cloned().collect();
        keys.extend(fresh.keys().cloned());
        let changed = keys.into_iter().filter(|k| ids_of(rooms.get(k)) != ids_of(fresh.get(k))).collect();
        *rooms = fresh;
        changed
    };
    for room in changed {
        broadcast_roster(state, &room);
    }
    for (server_id, people) in listed {
        let mut retry: HashSet<(String, i64)> =
            people.iter().map(|(room, _, uid)| (room.clone(), *uid)).filter(|who| retry.contains(who)).collect();
        if let Err(e) = check_listed(state, server_id, people, &mut retry).await {
            tracing::warn!(server_id, error = ?e, "сверка: не удалось проверить доступ в голосе — повтор при следующей");
            state.inner.presence.unapplied().extend(retry);
        }
    }
    Ok(())
}

/// Выкинуть тех, у кого нет доступа в их комнату; людям из `retry` снова применить права (и убрать их оттуда).
/// Ошибка базы — дальше никого не трогать.
async fn check_listed(
    state: &AppState,
    server_id: i64,
    people: Vec<(String, i64, i64)>,
    retry: &mut HashSet<(String, i64)>,
) -> AppResult<()> {
    let lock = state.inner.voice_locks.of(server_id);
    let _turn = lock.lock().await;
    let mut access = snapshot(state, server_id).await?;
    for (room, channel_id, uid) in people {
        match connect_perms(access.as_ref(), channel_id, uid) {
            None => {
                tracing::warn!(%room, user_id = uid, "участник без доступа в комнате — выкидываю");
                remove_from_room(state, &room, uid).await;
            }
            Some(perms) if retry.remove(&(room.clone(), uid)) => set_sources(state, &room, uid, perms).await,
            Some(_) => continue,
        }
        // пока отвечал LiveKit, права могли измениться
        access = snapshot(state, server_id).await?;
    }
    Ok(())
}

/// Свежий снимок доступа; None — сервера нет.
async fn snapshot(state: &AppState, server_id: i64) -> AppResult<Option<Access>> {
    match Access::read(&state.inner.db, server_id).await {
        Ok(access) => Ok(Some(access)),
        Err(AppError::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Права человека в голосовом канале, если ему можно там быть (VIEW_CHANNEL и CONNECT). Нет сервера, канала или
/// это не участник — None.
fn connect_perms(access: Option<&Access>, channel_id: i64, user_id: i64) -> Option<u32> {
    let access = access?;
    let perms = access.voice_channels().any(|c| c == channel_id).then(|| access.perms(user_id, Object::Channel(channel_id)))?;
    perm::has(perms, perm::VIEW_CHANNEL | perm::CONNECT).then_some(perms)
}

/// Выкинуть человека из всех голосовых комнат сервера, дождавшись LiveKit.
pub async fn kick_from_server_voice(state: &AppState, server_id: i64, user_id: i64) {
    for room in state.inner.presence.rooms_of(server_id, user_id) {
        remove_from_room(state, &room, user_id).await;
    }
}

/// Пересчитать права всех, кто в голосе на сервере, — в каждой комнате по её каналу. Пересчёты одного сервера идут
/// по очереди. Ошибки LiveKit и базы запрос не срывают: изменение прав уже сохранено, остальное доделает сверка.
pub async fn refresh_server(state: &AppState, server_id: i64) {
    let lock = state.inner.voice_locks.of(server_id);
    let _turn = lock.lock().await;
    for (room, channel_id, uid) in state.inner.presence.people_of(server_id) {
        refresh_member(state, server_id, &room, channel_id, uid).await;
    }
}

/// Без доступа в канал — выкинуть из комнаты, иначе обновить, что человек может публиковать.
async fn refresh_member(state: &AppState, server_id: i64, room: &str, channel_id: i64, user_id: i64) {
    // Снимок — на каждого: пока LiveKit отвечал по предыдущему, права могли измениться.
    let access = match snapshot(state, server_id).await {
        Ok(access) => access,
        Err(e) => {
            tracing::warn!(%room, user_id, error = ?e, "не удалось пересчитать права в голосе");
            state.inner.presence.unapplied().insert((room.to_string(), user_id));
            return;
        }
    };
    let Some(perms) = connect_perms(access.as_ref(), channel_id, user_id) else {
        remove_from_room(state, room, user_id).await;
        return;
    };
    set_sources(state, room, user_id, perms).await;
}

/// Обновить, что человек может публиковать. Неудачу повторит сверка.
async fn set_sources(state: &AppState, room: &str, user_id: i64, perms: u32) {
    let done = state.inner.rooms.set_sources(room, &user_id.to_string(), &sources_for(perms)).await;
    let who = (room.to_string(), user_id);
    match done {
        Ok(()) => {
            state.inner.presence.unapplied().remove(&who);
        }
        Err(e) => {
            tracing::warn!(%room, user_id, error = ?e, "не удалось обновить права в голосе");
            state.inner.presence.unapplied().insert(who);
        }
    }
}

/// Выкинуть из комнаты. Из состава — сразу: LiveKit может отвечать долго или быть недоступен.
pub async fn remove_from_room(state: &AppState, room: &str, user_id: i64) {
    left(state, room, user_id, None);
    if let Err(e) = state.inner.rooms.remove(room, &user_id.to_string()).await {
        tracing::warn!(%room, user_id, error = ?e, "не удалось выкинуть из комнаты");
    }
}

/// Выкинуть людей (комната, человек), не дожидаясь LiveKit: из состава — сразу, из комнат — в фоне.
pub fn remove_in_background(state: &AppState, people: Vec<(String, i64)>) {
    for (room, uid) in people {
        left(state, &room, uid, None);
        let state = state.clone();
        tokio::spawn(async move { remove_from_room(&state, &room, uid).await });
    }
}

// ---------------------------------------------------------------- HTTP

/// `POST /livekit/webhook` — события LiveKit (подпись: JWT с sha256 тела, ключ API).
pub async fn webhook(State(state): State<AppState>, headers: HeaderMap, body: String) -> AppResult<StatusCode> {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.strip_prefix("Bearer ").unwrap_or(v).trim())
        .filter(|v| !v.is_empty())
        .ok_or(AppError::Unauthorized)?;
    let lk = &state.inner.livekit;
    let receiver = WebhookReceiver::new(TokenVerifier::with_api_key(&lk.api_key, &lk.api_secret));
    let ev = receiver.receive(&body, auth).map_err(|e| {
        tracing::warn!(error = %e, "webhook rejected");
        AppError::Unauthorized
    })?;
    let room = ev.room.as_ref().map(|r| r.name.as_str()).unwrap_or("");
    if !is_ours(room) {
        return Ok(StatusCode::OK);
    }
    let participant = ev.participant.as_ref();
    let uid = participant.and_then(|p| p.identity.parse::<i64>().ok());
    let sid = participant.map(|p| p.sid.as_str()).unwrap_or("");
    match (ev.event.as_str(), uid) {
        ("participant_joined", Some(uid)) => {
            // Токен мог быть выдан до кика/бана или подобран: пускаем только тех, у кого сейчас есть доступ.
            if may_be_in_room(&state, room, uid).await {
                joined(&state, room, uid, sid)
            } else {
                tracing::warn!(%room, user_id = uid, "участник без доступа в комнате — выкидываю");
                remove_from_room(&state, room, uid).await;
            }
        }
        ("participant_left" | "participant_connection_aborted", Some(uid)) => left(&state, room, uid, Some(sid)),
        ("room_finished", _) => room_finished(&state, room),
        _ => {}
    }
    tracing::debug!(event = %ev.event, %room, ?uid, "livekit webhook");
    Ok(StatusCode::OK)
}

/// Есть ли у пользователя сейчас доступ в эту комнату (голосовой канал сервера — VIEW_CHANNEL и CONNECT в нём,
/// или звонок в ЛС). Ошибка базы — доступа нет.
async fn may_be_in_room(state: &AppState, room: &str, user_id: i64) -> bool {
    if let Some((server_id, channel_id)) = parse_room(room) {
        return match crate::perm::channel_member(&state.inner.db, channel_id, user_id).await {
            Ok((m, row)) => m.server_id == server_id && row.kind == "voice" && proto::perm::has(m.perms, proto::perm::CONNECT),
            Err(AppError::NotFound) => false,
            Err(e) => {
                tracing::error!(%room, user_id, error = ?e, "не удалось проверить доступ в комнату");
                false
            }
        };
    }
    if let Some(dm) = crate::dm::parse_dm_room(room) {
        return matches!(crate::dm::dm_member(&state.inner.db, dm, user_id).await, Ok(Some(_)));
    }
    if let Some(call) = crate::groupcalls::parse_room(room) {
        return state.inner.group_calls.may_join(call, user_id);
    }
    false
}

/// `GET /servers/{id}/voice` — кто в каких голосовых каналах сервера (только видимых).
pub async fn server_voice(State(state): State<AppState>, user: AuthUser, Path(id): Path<i64>) -> AppResult<Json<Vec<VoiceRoster>>> {
    let access = Access::read(&state.inner.db, id).await?;
    access.member(user.id).ok_or(AppError::NotFound)?;
    let mut rosters = state.inner.presence.of_server(id);
    rosters.retain(|r| proto::perm::has(access.perms(user.id, Object::Channel(r.channel_id)), proto::perm::VIEW_CHANNEL));
    Ok(Json(rosters))
}

/// Настоящий RoomService LiveKit.
pub struct LiveKitRooms {
    client: RoomClient,
}

impl LiveKitRooms {
    /// `api_url` — https-адрес LiveKit (пусто — из публичного wss-адреса).
    pub fn new(api_url: &str, lk: &crate::config::LiveKitConfig) -> Self {
        let host = if api_url.is_empty() {
            lk.public_url.replacen("wss://", "https://", 1).replacen("ws://", "http://", 1)
        } else {
            api_url.to_string()
        };
        Self { client: RoomClient::with_api_key(&host, &lk.api_key, &lk.api_secret) }
    }
}

impl Rooms for LiveKitRooms {
    fn list(&self) -> BoxFut<'_, anyhow::Result<RoomListing>> {
        Box::pin(async move {
            let mut out = Vec::new();
            for room in self.client.list_rooms(Vec::new()).await? {
                if !is_ours(&room.name) {
                    continue;
                }
                let ps = self.client.list_participants(&room.name).await?;
                out.push((room.name, ps.into_iter().map(|p| p.identity).collect()));
            }
            Ok(out)
        })
    }

    fn remove<'a>(&'a self, room: &'a str, identity: &'a str) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move { Ok(self.client.remove_participant(room, identity).await?) })
    }

    fn set_sources<'a>(&'a self, room: &'a str, identity: &'a str, sources: &'a [&'static str]) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            use livekit_protocol::{ParticipantPermission, TrackSource};
            let source = |s: &str| match s {
                "microphone" => TrackSource::Microphone,
                "camera" => TrackSource::Camera,
                "screen_share" => TrackSource::ScreenShare,
                "screen_share_audio" => TrackSource::ScreenShareAudio,
                _ => TrackSource::Unknown,
            };
            // Разрешение заменяется целиком: всё, что есть в нашем токене (см. channels::join).
            let permission = ParticipantPermission {
                can_subscribe: true,
                can_publish: !sources.is_empty(),
                can_publish_data: true,
                can_publish_sources: sources.iter().map(|s| source(s) as i32).collect(),
                can_update_metadata: false,
                ..Default::default()
            };
            let opts = UpdateParticipantOptions { permission: Some(permission), ..Default::default() };
            self.client.update_participant(room, identity, opts).await?;
            Ok(())
        })
    }
}

/// Сверка при старте и раз в минуту.
pub fn spawn_reconciler(state: AppState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        let mut shutdown = state.inner.shutdown.subscribe();
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if let Err(e) = reconcile(&state).await {
                        tracing::warn!(error = ?e, "сверка голосовых комнат не удалась");
                    }
                }
                r = shutdown.changed() => {
                    if r.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_room_cases() {
        assert_eq!(parse_room("srv-3-ch-7"), Some((3, 7)));
        assert_eq!(parse_room("ch-7"), None);
        assert_eq!(parse_room("srv-x-ch-7"), None);
        assert_eq!(parse_room("srv-3-ch-"), None);
        assert_eq!(room_name(3, 7), "srv-3-ch-7");
    }

    #[test]
    fn sources_for_maps_bits() {
        use proto::perm;
        assert!(sources_for(0).is_empty());
        assert!(sources_for(perm::CONNECT).is_empty());
        assert_eq!(sources_for(perm::SPEAK), vec!["microphone"]);
        assert_eq!(sources_for(perm::CAMERA), vec!["camera"]);
        assert_eq!(sources_for(perm::STREAM), vec!["screen_share", "screen_share_audio"]);
        assert_eq!(sources_for(perm::ALL), vec!["microphone", "camera", "screen_share", "screen_share_audio"]);
    }
}

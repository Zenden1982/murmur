//! Чистая модель серверов (фаза 9.1): мои серверы, раскладка каналов, участники, кто в голосе, люди.
//! Всё меняется только через `apply` (события `/events`) и `set_*` (ответы API) — тестируется без UI.

use std::collections::HashMap;

use eframe::egui::Color32;
use proto::{Category, Channel, ChannelLayout, Member, PublicUser, Role, Server, ServerEvent, VoiceRoster};

#[derive(Default)]
pub struct Model {
    /// Мой user id (для прав и «моя роль»).
    pub me: Option<i64>,
    pub servers: Vec<Server>,
    pub active: Option<i64>,
    pub layouts: HashMap<i64, ChannelLayout>,
    pub members: HashMap<i64, Vec<Member>>,
    /// Канал → кто в голосе.
    pub voice: HashMap<i64, Vec<i64>>,
    pub users: HashMap<i64, PublicUser>,
    /// Счётчик удалений серверов (для отбраковки устаревших ответов загрузки).
    seq: u64,
    /// Сервер → номер удаления.
    removed: HashMap<i64, u64>,
}

impl Model {
    /// Список моих серверов (ответ `GET /servers`). Активный сохраняется, если он ещё есть.
    pub fn set_servers(&mut self, list: Vec<Server>) {
        self.servers = list;
        let gone: Vec<i64> = self.layouts.keys().copied().filter(|id| !self.has_server(*id)).collect();
        for id in gone {
            self.forget(id);
        }
        self.members.retain(|id, _| self.servers.iter().any(|s| s.id == *id));
        self.fix_active();
    }

    pub fn set_active(&mut self, id: i64) {
        if self.has_server(id) {
            self.active = Some(id);
        }
    }

    pub fn set_members(&mut self, server: i64, list: Vec<Member>) {
        if !self.has_server(server) {
            return;
        }
        for m in &list {
            self.users.insert(m.user.id, m.user.clone());
        }
        self.members.insert(server, list);
    }

    pub fn set_layout(&mut self, server: i64, layout: ChannelLayout) {
        if !self.has_server(server) {
            return;
        }
        self.layouts.insert(server, layout);
    }

    /// Ответ `GET /servers/{id}/voice`: все голосовые каналы сервера сразу.
    pub fn set_voice(&mut self, server: i64, rosters: Vec<VoiceRoster>) {
        if !self.has_server(server) {
            return;
        }
        for ch in self.channel_ids(server) {
            self.voice.remove(&ch);
        }
        for r in rosters {
            self.put_roster(r);
        }
    }

    #[cfg(test)]
    pub fn with_me(me: i64) -> Self {
        Self { me: Some(me), ..Default::default() }
    }

    /// Отметка для запроса загрузки: с ней сравнивается `accept_snapshot`.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Ответ загрузки, начатой при `since`, можно применить к серверу (его не удалили после начала запроса).
    pub fn accept_snapshot(&self, since: u64, server: i64) -> bool {
        self.removed.get(&server).is_none_or(|&s| s <= since)
    }

    /// Мой голосовой канал пропал: сервер ушёл или канал удалён (раскладка известна).
    pub fn voice_channel_gone(&self, ch: &Channel) -> bool {
        // звонок в ЛС к серверам не относится
        if crate::dms::is_dm(ch) {
            return false;
        }
        if !self.has_server(ch.server_id) {
            return true;
        }
        self.layouts.get(&ch.server_id).is_some_and(|l| !l.channels.iter().any(|c| c.id == ch.id))
    }

    /// Сервер есть, а раскладки ещё нет (вступил по событию) — надо загрузить.
    pub fn needs_load(&self, id: i64) -> bool {
        self.has_server(id) && !self.layouts.contains_key(&id)
    }

    /// Голосовой канал на моих серверах, где сейчас человек: (сервер, канал).
    pub fn voice_of(&self, uid: i64) -> Option<(&Server, &Channel)> {
        let (&ch, _) = self.voice.iter().filter(|(_, ids)| ids.contains(&uid)).min_by_key(|(ch, _)| **ch)?;
        self.channel_place(ch)
    }

    /// Сервер и канал по id канала (если раскладка известна).
    pub fn channel_place(&self, ch: i64) -> Option<(&Server, &Channel)> {
        self.layouts.iter().find_map(|(sid, l)| {
            let c = l.channels.iter().find(|c| c.id == ch)?;
            Some((self.server(*sid)?, c))
        })
    }

    /// Все голосовые каналы, где кто-то есть: (сервер, канал, кто), по порядку серверов.
    pub fn busy_voice(&self) -> Vec<(&Server, &Channel, &[i64])> {
        let mut out: Vec<_> = self
            .voice
            .iter()
            .filter(|(_, ids)| !ids.is_empty())
            .filter_map(|(ch, ids)| self.channel_place(*ch).map(|(s, c)| (s, c, ids.as_slice())))
            .collect();
        let order = |sid: i64| self.servers.iter().position(|s| s.id == sid).unwrap_or(usize::MAX);
        out.sort_by_key(|(s, c, _)| (order(s.id), c.position, c.id));
        out
    }

    /// Человек — участник сервера (по загруженному списку).
    pub fn is_member(&self, server: i64, uid: i64) -> bool {
        self.members.get(&server).is_some_and(|l| l.iter().any(|m| m.user.id == uid))
    }

    pub fn server(&self, id: i64) -> Option<&Server> {
        self.servers.iter().find(|s| s.id == id)
    }

    pub fn active_server(&self) -> Option<&Server> {
        self.active.and_then(|id| self.server(id))
    }

    fn has_server(&self, id: i64) -> bool {
        self.servers.iter().any(|s| s.id == id)
    }

    fn fix_active(&mut self) {
        if !self.active.is_some_and(|id| self.has_server(id)) {
            self.active = self.servers.first().map(|s| s.id);
        }
    }

    fn channel_ids(&self, server: i64) -> Vec<i64> {
        self.layouts.get(&server).map(|l| l.channels.iter().map(|c| c.id).collect()).unwrap_or_default()
    }

    /// Убрать всё, что знаем о сервере.
    fn forget(&mut self, server: i64) {
        for ch in self.channel_ids(server) {
            self.voice.remove(&ch);
        }
        self.layouts.remove(&server);
        self.members.remove(&server);
    }

    fn put_roster(&mut self, r: VoiceRoster) {
        if r.user_ids.is_empty() {
            self.voice.remove(&r.channel_id);
        } else {
            self.voice.insert(r.channel_id, r.user_ids);
        }
    }

    pub fn apply(&mut self, e: &ServerEvent) {
        match e {
            ServerEvent::ServerUpserted { server } => {
                self.removed.remove(&server.id);
                match self.servers.iter_mut().find(|s| s.id == server.id) {
                    Some(s) => *s = server.clone(),
                    None => self.servers.push(server.clone()),
                }
                self.fix_active();
            }
            ServerEvent::ServerRemoved { server_id } => {
                self.seq += 1;
                self.removed.insert(*server_id, self.seq);
                self.servers.retain(|s| s.id != *server_id);
                self.forget(*server_id);
                self.fix_active();
            }
            ServerEvent::MemberUpserted { server_id, member } => {
                self.users.insert(member.user.id, member.user.clone());
                if Some(member.user.id) == self.me
                    && let Some(s) = self.servers.iter_mut().find(|s| s.id == *server_id)
                {
                    s.my_role_id = member.role_id;
                    s.my_role_ids = member.role_ids.clone();
                }
                if let Some(list) = self.members.get_mut(server_id) {
                    match list.iter_mut().find(|m| m.user.id == member.user.id) {
                        Some(m) => *m = member.clone(),
                        None => list.push(member.clone()),
                    }
                }
            }
            ServerEvent::MemberRemoved { server_id, user_id } => {
                if let Some(list) = self.members.get_mut(server_id) {
                    list.retain(|m| m.user.id != *user_id);
                }
            }
            ServerEvent::LayoutChanged { server_id, layout } => self.set_layout(*server_id, layout.clone()),
            ServerEvent::Voice { roster, .. } => self.put_roster(roster.clone()),
            ServerEvent::UserUpdated { user } => {
                self.users.insert(user.id, user.clone());
                for list in self.members.values_mut() {
                    for m in list.iter_mut().filter(|m| m.user.id == user.id) {
                        m.user = user.clone();
                    }
                }
            }
            ServerEvent::Presence { user_id, online } => {
                for m in self.members.values_mut().flat_map(|l| l.iter_mut()).filter(|m| m.user.id == *user_id) {
                    m.online = *online;
                    if !online {
                        m.activity = None;
                    }
                }
            }
            ServerEvent::Activity { user_id, activity } => {
                for m in self.members.values_mut().flat_map(|l| l.iter_mut()).filter(|m| m.user.id == *user_id) {
                    m.activity = activity.clone();
                }
            }
            ServerEvent::MessageCreated { .. }
            | ServerEvent::MessageDeleted { .. }
            | ServerEvent::ReactionsChanged { .. }
            | ServerEvent::Hello
            | ServerEvent::Resync
            | ServerEvent::FriendsChanged
            | ServerEvent::Summon { .. }
            | ServerEvent::ReadState { .. }
            | ServerEvent::Call { .. }
            | ServerEvent::GroupCall { .. } => {}
        }
    }

    fn everyone(&self, server: i64) -> Option<&Role> {
        self.server(server)?.roles.iter().find(|r| r.is_everyone)
    }

    /// Роли человека без @everyone (id): свои — из сервера, чужие — из списка участников.
    fn role_ids_of(&self, server: i64, user: i64) -> Vec<i64> {
        if Some(user) == self.me
            && let Some(s) = self.server(server)
        {
            return s.my_role_ids.clone();
        }
        self.members.get(&server).and_then(|l| l.iter().find(|m| m.user.id == user)).map(|m| m.role_ids.clone()).unwrap_or_default()
    }

    /// Роли человека по убыванию позиции, без @everyone.
    pub fn member_roles(&self, server: i64, user: i64) -> Vec<&Role> {
        let Some(s) = self.server(server) else { return Vec::new() };
        let ids = self.role_ids_of(server, user);
        let mut roles: Vec<&Role> = s.roles.iter().filter(|r| !r.is_everyone && ids.contains(&r.id)).collect();
        roles.sort_by_key(|r| std::cmp::Reverse(r.position));
        roles
    }

    /// Итоговые права: @everyone + мои роли; владелец или ADMINISTRATOR — все.
    pub fn my_perms(&self, server: i64) -> u32 {
        let Some(me) = self.me else { return 0 };
        if self.server(server).is_none() {
            return 0;
        }
        let everyone = self.everyone(server).map_or(0, |r| r.permissions);
        proto::perm::effective(everyone, self.member_roles(server, me).iter().map(|r| r.permissions), self.is_owner(server))
    }

    pub fn has_perm(&self, server: i64, p: u32) -> bool {
        proto::perm::has(self.my_perms(server), p)
    }

    pub fn is_owner(&self, server: i64) -> bool {
        self.me.is_some() && self.server(server).map(|s| s.owner_id) == self.me
    }

    /// Позиция человека: высшая из его ролей (только @everyone — 0), владелец выше всех.
    pub fn position_of(&self, server: i64, user: i64) -> i32 {
        if self.server(server).is_some_and(|s| s.owner_id == user) {
            return i32::MAX;
        }
        self.member_roles(server, user).first().map_or(0, |r| r.position)
    }

    pub fn my_position(&self, server: i64) -> i32 {
        self.me.map_or(0, |me| self.position_of(server, me))
    }

    /// Действие над человеком (кик, бан, роль, выкинуть из голоса) — только если он строго ниже меня по позиции.
    pub fn can_act_on(&self, server: i64, user: i64) -> bool {
        if Some(user) == self.me {
            return false;
        }
        let known = self.server(server).is_some_and(|s| s.owner_id == user) || self.members.get(&server).is_some_and(|l| l.iter().any(|m| m.user.id == user));
        known && self.position_of(server, user) < self.my_position(server)
    }

    /// Выдать роль можно с MANAGE_ROLES и только строго ниже своей высшей (владельцу — любую, кроме @everyone).
    pub fn can_assign(&self, server: i64, role: i64) -> bool {
        let Some(r) = self.server(server).and_then(|s| s.roles.iter().find(|r| r.id == role)) else { return false };
        !r.is_everyone && self.has_perm(server, proto::perm::MANAGE_ROLES) && r.position < self.my_position(server)
    }

    /// Роли, которые я могу выдавать и снимать (по позиции и MANAGE_ROLES); добавлять — только без битов,
    /// которых нет у меня (владельцу и ADMINISTRATOR — любые), как проверяет сервер. По убыванию позиции.
    pub fn grantable_roles(&self, server: i64) -> Vec<&Role> {
        let mine = self.my_perms(server);
        let Some(s) = self.server(server) else { return Vec::new() };
        let mut out: Vec<&Role> = s.roles.iter().filter(|r| self.can_assign(server, r.id) && (mine == proto::perm::ALL || r.permissions & !mine == 0)).collect();
        out.sort_by_key(|r| std::cmp::Reverse(r.position));
        out
    }

    /// Править роль: то же, что выдавать; @everyone — любому с MANAGE_ROLES и хоть одной ролью (или владельцу).
    pub fn can_edit_role(&self, server: i64, role: i64) -> bool {
        let Some(r) = self.server(server).and_then(|s| s.roles.iter().find(|r| r.id == role)) else { return false };
        if r.is_everyone {
            return self.has_perm(server, proto::perm::MANAGE_ROLES) && self.my_position(server) > 0;
        }
        self.can_assign(server, role)
    }

    /// Бит прав в роли менять может только тот, у кого он есть сам (владелец и ADMINISTRATOR — любой).
    pub fn can_toggle_bit(&self, server: i64, bit: u32) -> bool {
        self.has_perm(server, bit)
    }

    /// Цвет имени — у высшей роли, у которой он задан.
    pub fn name_color(&self, server: i64, user: i64) -> Option<Color32> {
        self.member_roles(server, user).iter().find_map(|r| r.color).map(crate::theme::rgb)
    }

    /// Цвета имён всех участников сервера, у кого он есть (для ленты чата).
    pub fn name_colors(&self, server: i64) -> HashMap<i64, Color32> {
        let Some(list) = self.members.get(&server) else { return HashMap::new() };
        list.iter().filter_map(|m| Some((m.user.id, self.name_color(server, m.user.id)?))).collect()
    }

    /// Каналы по категориям: без категории — сверху, дальше категории по позиции; внутри — по позиции.
    pub fn sorted_layout(&self, server: i64) -> Vec<(Option<Category>, Vec<Channel>)> {
        let Some(l) = self.layouts.get(&server) else { return Vec::new() };
        let mut chans = l.channels.clone();
        chans.sort_by_key(|c| (c.position, c.id));
        let mut cats = l.categories.clone();
        cats.sort_by_key(|c| (c.position, c.id));
        let mut out = Vec::new();
        let loose: Vec<Channel> = chans
            .iter()
            .filter(|c| c.category_id.is_none_or(|id| !cats.iter().any(|k| k.id == id)))
            .cloned()
            .collect();
        if !loose.is_empty() {
            out.push((None, loose));
        }
        for cat in cats {
            let inside = chans.iter().filter(|c| c.category_id == Some(cat.id)).cloned().collect();
            out.push((Some(cat), inside));
        }
        out
    }

    /// Все каналы сервера (плоско, в порядке показа).
    pub fn channels(&self, server: i64) -> Vec<Channel> {
        self.sorted_layout(server).into_iter().flat_map(|(_, c)| c).collect()
    }

    pub fn in_voice(&self, channel: i64) -> &[i64] {
        self.voice.get(&channel).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn user(&self, id: i64) -> Option<&PublicUser> {
        self.users.get(&id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{ChannelKind, perm};

    fn roles() -> Vec<Role> {
        vec![
            Role { id: 9, name: "@everyone".into(), position: 0, permissions: perm::INVITE, is_everyone: true, ..Default::default() },
            Role { id: 11, name: "Админ".into(), position: 3, permissions: perm::ALL & !perm::ADMINISTRATOR & !perm::MANAGE_CHANNELS, ..Default::default() },
            Role { id: 12, name: "Модератор".into(), position: 2, permissions: perm::KICK | perm::BAN | perm::DISCONNECT | perm::MANAGE_ROLES, ..Default::default() },
            Role { id: 13, name: "Участник".into(), position: 1, permissions: perm::INVITE, ..Default::default() },
        ]
    }

    fn server(id: i64, my_role: i64) -> Server {
        Server { id, name: format!("s{id}"), icon: None, owner_id: 1, roles: roles(), my_role_id: my_role, my_role_ids: vec![my_role], ..Default::default() }
    }

    fn mem(u: i64, role: i64) -> Member {
        Member { user: user(u, &format!("u{u}")), role_id: role, role_ids: vec![role], online: false, activity: None }
    }

    fn user(id: i64, name: &str) -> PublicUser {
        PublicUser { id, name: name.into(), display_name: None, avatar: None }
    }

    fn ch(id: i64, cat: Option<i64>, pos: i32) -> Channel {
        Channel { id, name: format!("c{id}"), kind: ChannelKind::Voice, server_id: 1, category_id: cat, position: pos, user_limit: None }
    }

    #[test]
    fn apply_server_removed_switches_active() {
        let mut m = Model::default();
        m.set_servers(vec![server(1, 13), server(2, 13)]);
        m.set_active(2);
        m.apply(&ServerEvent::ServerRemoved { server_id: 2 });
        assert_eq!(m.servers.iter().map(|s| s.id).collect::<Vec<_>>(), vec![1]);
        assert_eq!(m.active, Some(1), "активным становится оставшийся сервер");
        m.apply(&ServerEvent::ServerRemoved { server_id: 1 });
        assert_eq!(m.active, None);
    }

    #[test]
    fn apply_layout_sorted_by_position() {
        let mut m = Model::default();
        m.set_servers(vec![server(1, 13)]);
        let layout = ChannelLayout {
            categories: vec![
                Category { id: 7, name: "Б".into(), position: 1 },
                Category { id: 6, name: "А".into(), position: 0 },
            ],
            channels: vec![ch(3, Some(7), 0), ch(2, None, 1), ch(1, None, 0), ch(5, Some(6), 1), ch(4, Some(6), 0)],
        };
        m.apply(&ServerEvent::LayoutChanged { server_id: 1, layout });
        let got: Vec<(Option<i64>, Vec<i64>)> = m
            .sorted_layout(1)
            .into_iter()
            .map(|(c, chs)| (c.map(|c| c.id), chs.iter().map(|c| c.id).collect()))
            .collect();
        assert_eq!(got, vec![(None, vec![1, 2]), (Some(6), vec![4, 5]), (Some(7), vec![3])]);
    }

    #[test]
    fn apply_voice_replaces_roster() {
        let mut m = Model::default();
        m.apply(&ServerEvent::Voice { server_id: 1, roster: VoiceRoster { channel_id: 5, user_ids: vec![1, 2] } });
        m.apply(&ServerEvent::Voice { server_id: 1, roster: VoiceRoster { channel_id: 5, user_ids: vec![2] } });
        assert_eq!(m.voice.get(&5), Some(&vec![2]));
        m.apply(&ServerEvent::Voice { server_id: 1, roster: VoiceRoster { channel_id: 5, user_ids: vec![] } });
        assert!(m.in_voice(5).is_empty());
    }

    #[test]
    fn apply_user_updated_changes_member_name() {
        let mut m = Model::default();
        m.set_servers(vec![server(1, 13)]);
        m.set_members(1, vec![mem(2, 13)]);
        let new = PublicUser { display_name: Some("Курису".into()), ..user(2, "kurisu") };
        m.apply(&ServerEvent::UserUpdated { user: new.clone() });
        assert_eq!(m.members[&1][0].user, new);
        assert_eq!(m.user(2).map(|u| u.shown_name()), Some("Курису"));
    }

    #[test]
    fn my_perms_from_role() {
        let mut m = Model::with_me(5);
        m.set_servers(vec![server(1, 12)]);
        assert_eq!(m.my_perms(1), perm::INVITE | perm::KICK | perm::BAN | perm::DISCONNECT | perm::MANAGE_ROLES);
        assert_eq!(m.my_perms(99), 0, "чужой сервер — прав нет");
        // Моя роль поменялась событием участника.
        m.apply(&ServerEvent::MemberUpserted { server_id: 1, member: mem(5, 13) });
        assert_eq!(m.my_perms(1), perm::INVITE);
    }

    #[test]
    fn upserted_server_without_layout_needs_load() {
        let mut m = Model::default();
        m.apply(&ServerEvent::ServerUpserted { server: server(3, 13) });
        assert!(m.needs_load(3), "вступил по событию — каналов ещё нет");
        m.set_layout(3, ChannelLayout { categories: vec![], channels: vec![] });
        assert!(!m.needs_load(3));
        assert!(!m.needs_load(99), "чужой сервер не грузим");
    }

    #[test]
    fn late_data_for_removed_server_is_ignored() {
        let mut m = Model::default();
        m.set_servers(vec![server(1, 13), server(2, 13)]);
        m.apply(&ServerEvent::ServerRemoved { server_id: 2 });
        m.set_layout(2, ChannelLayout { categories: vec![], channels: vec![ch(5, None, 0)] });
        m.set_members(2, vec![mem(7, 13)]);
        m.apply(&ServerEvent::LayoutChanged { server_id: 2, layout: ChannelLayout { categories: vec![], channels: vec![] } });
        assert!(!m.layouts.contains_key(&2), "раскладка ушедшего сервера не возвращается");
        assert!(!m.members.contains_key(&2));
        // вернулся по приглашению — надо загрузить заново
        m.apply(&ServerEvent::ServerUpserted { server: server(2, 13) });
        assert!(m.needs_load(2));
    }

    #[test]
    fn snapshot_started_before_removal_is_rejected() {
        let mut m = Model::default();
        m.set_servers(vec![server(1, 13), server(2, 13)]);
        let since = m.seq();
        m.apply(&ServerEvent::ServerRemoved { server_id: 2 });
        assert!(!m.accept_snapshot(since, 2), "ответ запроса, начатого до удаления, не воскрешает сервер");
        assert!(m.accept_snapshot(since, 1));
        assert!(m.accept_snapshot(m.seq(), 2), "запрос после удаления — честный ответ");
    }

    #[test]
    fn voice_channel_gone_when_server_or_channel_removed() {
        let mut m = Model::default();
        m.set_servers(vec![server(1, 13)]);
        m.set_layout(1, ChannelLayout { categories: vec![], channels: vec![ch(5, None, 0)] });
        let mine = ch(5, None, 0);
        assert!(!m.voice_channel_gone(&mine));
        m.set_layout(1, ChannelLayout { categories: vec![], channels: vec![] });
        assert!(m.voice_channel_gone(&mine), "канал удалён");
        m.set_layout(1, ChannelLayout { categories: vec![], channels: vec![ch(5, None, 0)] });
        m.apply(&ServerEvent::ServerRemoved { server_id: 1 });
        assert!(m.voice_channel_gone(&mine), "сервер пропал");
    }

    #[test]
    fn hierarchy_can_act_and_assign() {
        let mut m = Model::with_me(5);
        m.set_servers(vec![server(1, 12)]); // модератор
        m.set_members(1, vec![mem(5, 12), mem(6, 11), mem(7, 13), Member { user: user(8, "bare"), role_id: 9, ..Default::default() }]);
        assert!(!m.can_act_on(1, 6), "админ выше модератора");
        assert!(m.can_act_on(1, 7));
        assert!(m.can_act_on(1, 8), "только @everyone — позиция 0");
        assert!(!m.can_act_on(1, 5), "над собой — нет");
        assert!(!m.can_act_on(1, 1), "владельца не трогаем");
        assert!(m.can_assign(1, 13));
        assert!(!m.can_assign(1, 12), "свою роль — нет, только ниже");
        assert!(!m.can_assign(1, 9), "@everyone не выдаётся");
    }

    fn me_with(roles: Vec<i64>, owner: bool) -> Model {
        let mut m = Model::with_me(5);
        let mut s = server(1, roles.first().copied().unwrap_or(9));
        s.my_role_ids = roles;
        if owner {
            s.owner_id = 5;
        }
        m.set_servers(vec![s]);
        m
    }

    #[test]
    fn perms_or_of_roles_and_everyone() {
        let m = me_with(vec![12, 13], false);
        assert_eq!(m.my_perms(1), perm::INVITE | perm::KICK | perm::BAN | perm::DISCONNECT | perm::MANAGE_ROLES);
        assert_eq!(me_with(vec![], false).my_perms(1), perm::INVITE, "без ролей — только @everyone");
    }

    #[test]
    fn administrator_has_all() {
        let mut m = me_with(vec![13], false);
        m.servers[0].roles.push(Role { id: 20, name: "Админ".into(), position: 4, permissions: perm::ADMINISTRATOR, ..Default::default() });
        m.servers[0].my_role_ids.push(20);
        assert_eq!(m.my_perms(1), perm::ALL);
        assert!(m.has_perm(1, perm::MANAGE_CHANNELS));
        assert!(m.can_toggle_bit(1, perm::BAN));
    }

    #[test]
    fn grantable_roles_below_me_without_foreign_bits() {
        // модератор: ниже себя, только роли без чужих битов (у «Участника» — INVITE, он есть через @everyone)
        let m = me_with(vec![12], false);
        assert_eq!(m.grantable_roles(1).iter().map(|r| r.id).collect::<Vec<_>>(), vec![13]);
        let mut m = me_with(vec![12], false);
        m.servers[0].roles[3].permissions |= perm::MANAGE_SERVER;
        assert!(m.grantable_roles(1).is_empty(), "роль с битом, которого у меня нет, не выдаётся");
        // владелец — все, кроме @everyone, по убыванию позиции
        assert_eq!(me_with(vec![], true).grantable_roles(1).iter().map(|r| r.id).collect::<Vec<_>>(), vec![11, 12, 13]);
    }

    #[test]
    fn owner_without_roles_has_all() {
        let m = me_with(vec![], true);
        assert_eq!(m.my_perms(1), perm::ALL);
        assert_eq!(m.my_position(1), i32::MAX);
        assert!(m.can_assign(1, 11));
        assert!(!m.can_assign(1, 9), "@everyone не выдаётся и владельцу");
        assert!(m.can_edit_role(1, 9));
    }

    #[test]
    fn name_color_from_highest_colored_role() {
        let mut m = Model::with_me(5);
        let mut s = server(1, 11);
        s.my_role_ids = vec![11, 12, 13];
        s.roles[1].color = None; // высшая без цвета
        s.roles[2].color = Some(0x112233);
        s.roles[3].color = Some(0xFF0000);
        m.set_servers(vec![s]);
        m.set_members(1, vec![Member { user: user(6, "a"), role_id: 13, role_ids: vec![13], ..Default::default() }, mem(7, 12), Member { user: user(8, "n"), role_id: 9, ..Default::default() }]);
        assert_eq!(m.name_color(1, 5), Some(Color32::from_rgb(0x11, 0x22, 0x33)), "берётся следующая с цветом");
        assert_eq!(m.name_color(1, 6), Some(Color32::from_rgb(0xFF, 0, 0)));
        assert_eq!(m.name_color(1, 8), None, "ролей нет — цвета нет");
        assert_eq!(m.member_roles(1, 5).iter().map(|r| r.id).collect::<Vec<_>>(), vec![11, 12, 13]);
    }

    #[test]
    fn can_assign_only_below_me() {
        let m = me_with(vec![12], false); // модератор (поз. 2) с MANAGE_ROLES
        assert!(m.can_assign(1, 13));
        assert!(!m.can_assign(1, 12));
        assert!(!m.can_assign(1, 11));
        assert!(m.can_edit_role(1, 9), "@everyone править можно: я выше 0");
        assert!(!me_with(vec![13], false).can_assign(1, 9));
        assert!(!me_with(vec![13], false).can_edit_role(1, 9), "без MANAGE_ROLES — нет");
    }

    #[test]
    fn can_toggle_only_own_bits() {
        let m = me_with(vec![12], false);
        assert!(m.can_toggle_bit(1, perm::KICK));
        assert!(!m.can_toggle_bit(1, perm::MANAGE_CHANNELS));
        assert!(me_with(vec![], true).can_toggle_bit(1, perm::MANAGE_CHANNELS));
    }

    #[test]
    fn name_colors_only_colored() {
        let mut m = Model::with_me(5);
        m.set_servers(vec![server(1, 13)]);
        m.servers[0].roles[2].color = Some(0x14B8A6); // Модератор
        m.set_members(1, vec![mem(6, 12), mem(7, 13)]);
        assert_eq!(m.name_colors(1), HashMap::from([(6, Color32::from_rgb(0x14, 0xB8, 0xA6))]));
        assert!(m.name_colors(99).is_empty());
    }

    #[test]
    fn member_upserted_for_me_updates_role_ids() {
        let mut m = Model::with_me(5);
        m.set_servers(vec![server(1, 13)]);
        m.apply(&ServerEvent::MemberUpserted { server_id: 1, member: Member { user: user(5, "me"), role_id: 12, role_ids: vec![12, 13], ..Default::default() } });
        assert_eq!(m.servers[0].my_role_id, 12);
        assert_eq!(m.servers[0].my_role_ids, vec![12, 13]);
    }
}

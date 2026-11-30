//! Демо-каналы для скриншотов без сервера (MURMUR_DEMO, только debug): раскладка с замками и права каналов и категорий.

use proto::perm::{self, Overwrite};
use proto::{AccessInfo, AccessOverwrite, AccessTarget, Category, Channel, ChannelKind, ChannelLayout, PublicUser};

use crate::api::AccessObject;
use crate::channel_access_ui::{is_private, row_of};
use crate::model::Model;

/// Раскладка демо-сервера глазами «меня» (роли и участники уже в модели) и права всех каналов и категорий.
pub fn data(model: &Model, server: i64) -> (ChannelLayout, Vec<(AccessObject, AccessInfo)>) {
    use AccessTarget::{Role, User};
    let view = perm::VIEW_CHANNEL;
    let read = view | perm::READ_HISTORY;
    let write = read | perm::SEND_MESSAGES;
    let voice = view | perm::CONNECT;
    let row = |target, allow, deny| AccessOverwrite { target, allow, deny, user: None };
    // ушедший: в модели его нет, имя приходит вместе со строкой
    let okabe = PublicUser { id: 99, name: "okabe".into(), display_name: Some("Окабе".into()), avatar: None };
    let gone = AccessOverwrite { user: Some(okabe), ..row(User(99), 0, perm::SEND_MESSAGES) };
    let closed = || row(Role(1), 0, view);
    let team = vec![row(Role(4), voice, 0), row(Role(3), voice, 0), row(User(3), voice, 0), closed()];
    let release = vec![
        row(Role(4), write | perm::ATTACH_FILES, 0),
        row(Role(3), write, perm::ATTACH_FILES),
        row(User(3), write | perm::ATTACH_FILES, 0),
        gone,
        closed(),
    ];
    let quiet = vec![row(Role(4), view, 0), closed()];

    let mut access = Vec::new();
    let mut add = |obj, overwrites: Vec<AccessOverwrite>, synced, bits| {
        let private_set = perm::has(row_of(&overwrites, Role(1)).deny, view);
        let private = is_private(model, server, &overwrites);
        let me = model.me.unwrap_or_default();
        let roles: Vec<Overwrite> = model.member_roles(server, me).iter().map(|r| row_of(&overwrites, Role(r.id))).collect();
        let my_perms = perm::in_channel(model.my_perms(server), bits, row_of(&overwrites, Role(1)), roles, row_of(&overwrites, User(me)));
        access.push((obj, AccessInfo { private, private_set, synced, overwrites }));
        (Some(my_perms), private)
    };
    let mut categories = Vec::new();
    for (id, name, rows) in [(10, "Команда", team.clone()), (11, "Игры", vec![]), (12, "Очень длинное название закрытой категории", quiet.clone())] {
        let (my_perms, private) = add(AccessObject::Category(id), rows, false, perm::CATEGORY_BITS);
        categories.push(Category { id, name: name.into(), position: categories.len() as i32, my_perms, private });
    }
    let mut channels = Vec::new();
    for (id, name, kind, category_id, user_limit, rows, synced) in [
        (3, "общий", ChannelKind::Text, None, None, vec![], false),
        (4, "учёба", ChannelKind::Text, None, None, vec![], false),
        (1, "General", ChannelKind::Voice, None, None, vec![], false),
        (2, "Тихая", ChannelKind::Voice, None, None, vec![], false),
        (5, "планы-релиза", ChannelKind::Text, Some(10), None, release, false),
        (6, "совещание", ChannelKind::Voice, Some(10), Some(8), team, true),
        (7, "закрытый-голосовой-канал-с-длинным-названием", ChannelKind::Voice, Some(12), Some(10), quiet.clone(), true),
        (8, "закрытый-текстовый-канал-с-длинным-названием", ChannelKind::Text, Some(12), None, quiet, true),
    ] {
        let (my_perms, private) = add(AccessObject::Channel(id), rows, synced, perm::channel_bits(kind));
        let position = channels.len() as i32;
        channels.push(Channel { id, name: name.into(), kind, server_id: server, category_id, position, user_limit, my_perms, private, synced });
    }
    // как на бэкенде: чего не видно, того в раскладке нет
    let seen = |p: Option<u32>| p.is_some_and(|p| perm::has(p, view));
    channels.retain(|c| seen(c.my_perms));
    categories.retain(|c| seen(c.my_perms) || channels.iter().any(|ch| ch.category_id == Some(c.id)));
    (ChannelLayout { categories, channels }, access)
}

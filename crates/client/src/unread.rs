//! Непрочитанные сообщения: счётчики по каналам (текстовые каналы серверов и ЛС).
//! Источник — `GET /unread` при входе и переподключении, дальше — события `message_created` / `read_state`.
//! Чистая модель (без UI и сети): что прочитано здесь, забирает приложение (`take_to_send`) и шлёт на сервер.

use std::collections::{HashMap, HashSet};

use proto::{Message, UnreadChannel};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Entry {
    /// Сервер канала; None — ЛС.
    server: Option<i64>,
    count: u32,
    last: i64,
}

#[derive(Default)]
pub struct Unread {
    map: HashMap<i64, Entry>,
    /// Прочитано здесь, ещё не отправлено: канал → до какого сообщения.
    to_send: HashMap<i64, i64>,
}

impl Unread {
    /// Ответ `GET /unread` — всё заново, кроме каналов `keep` (без права читать историю): сервер про них не сообщает,
    /// их счётчики — только по сообщениям из событий.
    pub fn set(&mut self, list: Vec<UnreadChannel>, keep: &HashSet<i64>) {
        self.map.retain(|ch, _| keep.contains(ch));
        let list = list.into_iter().filter(|u| u.count > 0 && !keep.contains(&u.channel_id));
        self.map.extend(list.map(|u| (u.channel_id, Entry { server: u.server_id, count: u.count, last: u.last_message_id })));
    }

    /// Канал пропал или его история закрыта: забыть счётчик и неотправленную отметку.
    pub fn forget(&mut self, channel: i64) {
        self.map.remove(&channel);
        self.to_send.remove(&channel);
    }

    /// Новое сообщение. Своё — канал прочитан (сервер это уже знает).
    pub fn on_message(&mut self, m: &Message, server: Option<i64>, me: Option<i64>) {
        if Some(m.author.id) == me {
            self.map.remove(&m.channel_id);
            return;
        }
        let e = self.map.entry(m.channel_id).or_insert(Entry { server, count: 0, last: 0 });
        if m.id > e.last {
            e.count = e.count.saturating_add(1);
            e.last = m.id;
        }
    }

    /// Прочитано на другом моём клиенте (или подтверждение этого).
    pub fn on_read(&mut self, channel: i64, upto: i64) {
        if self.map.get(&channel).is_some_and(|e| e.last <= upto) {
            self.map.remove(&channel);
        }
    }

    /// Канал открыт и на виду — прочитан; сервер узнает через `take_to_send`.
    pub fn mark_read(&mut self, channel: i64) {
        if let Some(e) = self.map.remove(&channel) {
            let v = self.to_send.entry(channel).or_insert(0);
            *v = (*v).max(e.last);
        }
    }

    pub fn take_to_send(&mut self) -> Vec<(i64, i64)> {
        self.to_send.drain().collect()
    }

    pub fn count(&self, channel: i64) -> u32 {
        self.map.get(&channel).map(|e| e.count).unwrap_or(0)
    }

    /// Есть непрочитанное среди подходящих текстовых каналов сервера.
    pub fn server_has_where(&self, server: i64, include: impl Fn(i64) -> bool) -> bool {
        self.map.iter().any(|(&ch, e)| e.server == Some(server) && include(ch))
    }

    /// Для бейджа исключаем заглушённые ЛС, сами счётчики остаются.
    pub fn dm_total_where(&self, include: impl Fn(i64) -> bool) -> u32 {
        self.map.iter().filter_map(|(&ch, e)| (e.server.is_none() && include(ch)).then_some(e.count)).sum()
    }
}

/// Число для бейджа: «7», «99+».
pub fn badge_text(n: u32) -> String {
    if n > 99 { "99+".into() } else { n.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::Author;

    fn msg(id: i64, ch: i64, author: i64) -> Message {
        Message {
            id,
            channel_id: ch,
            author: Author { id: author, name: format!("u{author}"), display_name: None, avatar: None },
            content: "x".into(),
            created_at: 0,
            edited_at: None,
            reply_to: None,
            quote: None,
            reply_ping: false,
            attachments: Vec::new(),
            reactions: Vec::new(),
            sticker: None,
            mention_everyone: None,
        }
    }

    #[test]
    fn counts_and_reads() {
        let mut u = Unread::default();
        u.set(vec![UnreadChannel { channel_id: 5, server_id: Some(1), count: 2, last_message_id: 10 }], &HashSet::new());
        assert!(u.server_has_where(1, |_| true));
        u.on_message(&msg(11, 5, 2), Some(1), Some(1));
        assert_eq!(u.count(5), 3);
        // повтор того же сообщения (дочитка после переподключения) не считается
        u.on_message(&msg(11, 5, 2), Some(1), Some(1));
        assert_eq!(u.count(5), 3);
        u.on_message(&msg(20, 7, 2), None, Some(1));
        u.on_message(&msg(21, 7, 2), None, Some(1));
        assert_eq!(u.dm_total_where(|_| true), 2);
        // прочитано на другом клиенте не всё — остаётся
        u.on_read(7, 20);
        assert_eq!(u.count(7), 2);
        u.on_read(7, 21);
        assert_eq!(u.count(7), 0);
        // открыл канал — прочитан, на сервер уйдёт последнее
        u.mark_read(5);
        assert!(!u.server_has_where(1, |_| true));
        assert_eq!(u.take_to_send(), vec![(5, 11)]);
        assert!(u.take_to_send().is_empty());
        // своё сообщение — всё прочитано
        u.on_message(&msg(30, 5, 2), Some(1), Some(1));
        u.on_message(&msg(31, 5, 1), Some(1), Some(1));
        assert_eq!(u.count(5), 0);
    }

    #[test]
    fn badge_filters_preserve_counts_and_scope() {
        let mut u = Unread::default();
        for (ch, server) in [(1, Some(10)), (2, Some(20)), (3, None), (4, None)] {
            u.on_message(&msg(1, ch, 2), server, Some(1));
        }
        u.on_message(&msg(2, 4, 2), None, Some(1));
        assert!(!u.server_has_where(10, |ch| ch != 1));
        assert!(u.server_has_where(20, |ch| ch != 1));
        assert!(u.server_has_where(10, |_| true));
        assert_eq!(u.dm_total_where(|ch| ch != 4), 1);
        assert_eq!(u.dm_total_where(|_| true), 3);
    }

    #[test]
    fn badge() {
        assert_eq!(badge_text(7), "7");
        assert_eq!(badge_text(100), "99+");
    }

    #[test]
    fn unread_set_keeps_live_only() {
        let server = |channel_id, count| UnreadChannel { channel_id, server_id: Some(1), count, last_message_id: 10 };
        let mut u = Unread::default();
        u.on_message(&msg(11, 5, 2), Some(1), Some(1));
        u.on_message(&msg(12, 6, 2), Some(1), Some(1));
        // 5 и 7 — без истории; в ответе про них может быть только устаревшее
        u.set(vec![server(5, 9), server(7, 3), server(8, 2)], &HashSet::from([5, 7]));
        assert_eq!(u.count(5), 1, "счётчик канала без истории остался своим");
        assert_eq!(u.count(6), 0, "обычный канал — по ответу сервера");
        assert_eq!(u.count(7), 0);
        assert_eq!(u.count(8), 2);
    }

    #[test]
    fn forget_drops_count_and_pending_read() {
        let mut u = Unread::default();
        u.on_message(&msg(11, 5, 2), Some(1), Some(1));
        u.mark_read(5);
        u.on_message(&msg(12, 5, 2), Some(1), Some(1));
        u.forget(5);
        assert_eq!(u.count(5), 0);
        assert!(!u.server_has_where(1, |_| true));
        assert!(u.take_to_send().is_empty());
    }
}

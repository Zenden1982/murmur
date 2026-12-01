//! Сообщения «вживую»: кто какие сообщения получил событием, не имея READ_HISTORY. Такому человеку доступны их
//! вложения и приходят их правки. Только в памяти:
//! после перезапуска пары пропадают. Сама пара доступа не даёт — VIEW_CHANNEL проверяется отдельно и раньше.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Mutex, MutexGuard, PoisonError},
};

/// Сообщений на человека; лишнее вытесняет самое старое.
pub const PER_USER: usize = 2000;
/// Сколько живёт пара.
pub const TTL_SECS: i64 = 24 * 3600;

struct Grant {
    channel: i64,
    message: i64,
    added: i64,
}

impl Grant {
    fn expired(&self, now: i64) -> bool {
        now - self.added > TTL_SECS
    }
}

/// Пары «человек — сообщение»: у каждого человека — от старых к новым.
#[derive(Default)]
pub struct LiveGrants(Mutex<HashMap<i64, VecDeque<Grant>>>);

impl LiveGrants {
    fn lock(&self) -> MutexGuard<'_, HashMap<i64, VecDeque<Grant>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Оставить только пары, для которых `keep(человек, пара)` верно.
    fn retain(&self, keep: impl Fn(i64, &Grant) -> bool) {
        self.lock().retain(|user, list| {
            list.retain(|g| keep(*user, g));
            !list.is_empty()
        });
    }

    /// Запомнить пару. Заодно убирает просроченные у всех.
    pub fn add(&self, user: i64, channel: i64, message: i64, now: i64) {
        let mut grants = self.lock();
        grants.retain(|_, list| {
            while list.front().is_some_and(|g| g.expired(now)) {
                list.pop_front();
            }
            !list.is_empty()
        });
        let list = grants.entry(user).or_default();
        if list.len() >= PER_USER {
            list.pop_front();
        }
        list.push_back(Grant { channel, message, added: now });
    }

    /// Приходило ли сообщение этому человеку вживую. Вызывать только после проверки VIEW_CHANNEL.
    pub fn allows(&self, user: i64, message: i64, now: i64) -> bool {
        self.lock().get(&user).is_some_and(|list| list.iter().any(|g| g.message == message && !g.expired(now)))
    }

    /// Канал видят только `keep` — пары остальных в нём удаляются.
    pub fn prune(&self, channel: i64, keep: &HashSet<i64>) {
        self.retain(|user, g| g.channel != channel || keep.contains(&user));
    }

    pub fn drop_channel(&self, channel: i64) {
        self.retain(|_, g| g.channel != channel);
    }

    pub fn drop_message(&self, message: i64) {
        self.retain(|_, g| g.message != message);
    }

    /// Забыть всё: неизвестно, кто какие каналы видит.
    pub fn clear(&self) {
        self.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_is_for_one_person_and_message() {
        let g = LiveGrants::default();
        g.add(1, 10, 100, 0);
        assert!(g.allows(1, 100, 0));
        assert!(!g.allows(2, 100, 0) && !g.allows(1, 101, 0));
    }

    #[test]
    fn oldest_is_evicted_over_limit() {
        let g = LiveGrants::default();
        for m in 1..=PER_USER as i64 {
            g.add(1, 10, m, 0);
        }
        g.add(2, 10, 1, 0);
        assert!(g.allows(1, 1, 0));
        g.add(1, 10, PER_USER as i64 + 1, 0);
        assert!(!g.allows(1, 1, 0), "501-я пара вытесняет первую");
        assert!(g.allows(1, 2, 0) && g.allows(1, PER_USER as i64 + 1, 0));
        assert!(g.allows(2, 1, 0), "у другого человека — свой предел");
    }

    #[test]
    fn expires_after_a_day() {
        let g = LiveGrants::default();
        g.add(1, 10, 100, 1000);
        assert!(g.allows(1, 100, 1000 + TTL_SECS));
        assert!(!g.allows(1, 100, 1000 + TTL_SECS + 1));
        // новая пара убирает из памяти просроченные, в том числе чужие
        g.add(2, 10, 101, 1000 + TTL_SECS + 1);
        assert!(!g.allows(1, 100, 1000), "просроченная удалена");
    }

    #[test]
    fn prune_and_drop() {
        let g = LiveGrants::default();
        for (user, channel, message) in [(1, 10, 100), (2, 10, 100), (1, 20, 200), (2, 20, 201)] {
            g.add(user, channel, message, 0);
        }
        g.prune(10, &HashSet::from([2]));
        assert!(!g.allows(1, 100, 0), "не видит канал — пары нет");
        assert!(g.allows(2, 100, 0) && g.allows(1, 200, 0), "остальные и другие каналы не тронуты");
        g.prune(10, &HashSet::from([1, 2]));
        assert!(!g.allows(1, 100, 0), "сама не возвращается");
        g.drop_message(201);
        assert!(!g.allows(2, 201, 0) && g.allows(1, 200, 0));
        g.drop_channel(20);
        assert!(!g.allows(1, 200, 0) && g.allows(2, 100, 0));
    }
}

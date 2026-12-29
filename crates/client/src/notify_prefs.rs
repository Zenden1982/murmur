//! Настройки уведомлений текущего пользователя. Время — unix-секунды.

use std::collections::HashMap;

use chrono::{Datelike, Local, TimeZone};
use proto::{NotifyKind, NotifyLevel, NotifySetting};

#[derive(Default, Clone)]
pub struct NotifyPrefs {
    map: HashMap<(NotifyKind, i64), NotifySetting>,
    /// None до первой успешной загрузки, Some(false) на старом сервере.
    pub supported: Option<bool>,
}

#[derive(Clone, Copy, Default)]
pub struct Hit {
    pub me: bool,
    pub all: bool,
    pub reply: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Alert {
    pub mention: bool,
}

impl NotifyPrefs {
    pub fn set_all(&mut self, settings: Vec<NotifySetting>) {
        self.map.clear();
        self.supported = Some(true);
        for setting in settings {
            self.apply(setting);
        }
    }

    pub fn apply(&mut self, setting: NotifySetting) {
        let key = (setting.kind, setting.target_id);
        if setting.level.is_none() && setting.muted_until.is_none() && !setting.suppress_everyone {
            self.map.remove(&key);
        } else {
            self.map.insert(key, setting);
        }
    }

    pub fn get(&self, kind: NotifyKind, id: i64) -> Option<&NotifySetting> {
        self.map.get(&(kind, id))
    }

    pub fn setting(&self, kind: NotifyKind, id: i64) -> NotifySetting {
        self.get(kind, id).cloned().unwrap_or(NotifySetting {
            kind,
            target_id: id,
            level: None,
            muted_until: None,
            suppress_everyone: false,
        })
    }

    fn active_until(&self, kind: NotifyKind, id: i64, now: i64) -> Option<i64> {
        self.get(kind, id)?.muted_until.filter(|&t| t == 0 || t > now)
    }

    pub fn muted(&self, kind: NotifyKind, id: i64, now: i64) -> bool {
        self.active_until(kind, id, now).is_some()
    }

    pub fn next_expiry(&self, now: i64) -> Option<i64> {
        self.map.values().filter_map(|s| s.muted_until).filter(|&t| t != 0 && t > now).min()
    }

    /// Звук вернётся, когда истекут оба срока. Ноль означает бессрочное заглушение.
    pub fn channel_muted_until(&self, server: Option<i64>, ch: i64, now: i64) -> Option<i64> {
        let channel = self.active_until(NotifyKind::Channel, ch, now);
        let parent = server.and_then(|id| self.active_until(NotifyKind::Server, id, now));
        if channel == Some(0) || parent == Some(0) { Some(0) } else { channel.max(parent) }
    }

    pub fn channel_muted(&self, server: Option<i64>, ch: i64, now: i64) -> bool {
        self.channel_muted_until(server, ch, now).is_some()
    }

    pub fn level(&self, server: Option<i64>, ch: i64) -> NotifyLevel {
        self.get(NotifyKind::Channel, ch)
            .and_then(|s| s.level)
            .or_else(|| self.get(NotifyKind::Server, server?)?.level)
            .unwrap_or(NotifyLevel::Mentions)
    }

    /// None вместо id сервера означает ЛС. Общие флаги клиента проверяет приложение.
    pub fn decide(&self, server: Option<i64>, ch: i64, hit: Hit, now: i64) -> Option<Alert> {
        let Some(id) = server else {
            return (!self.muted(NotifyKind::Channel, ch, now)).then_some(Alert { mention: false });
        };
        let level = self.level(server, ch);
        if level == NotifyLevel::None {
            return None;
        }
        let mention = hit.me || hit.reply
            || (hit.all && !self.get(NotifyKind::Server, id).is_some_and(|s| s.suppress_everyone));
        (mention || (level == NotifyLevel::All && !self.channel_muted(server, ch, now))).then_some(Alert { mention })
    }
}

pub fn muted_until_text(until: Option<i64>, now: i64) -> Option<String> {
    const MONTHS: [&str; 12] =
        ["янв.", "февр.", "мар.", "апр.", "мая", "июн.", "июл.", "авг.", "сент.", "окт.", "нояб.", "дек."];
    let until = until?;
    if until == 0 {
        return Some("пока не включу".into());
    }
    if until <= now {
        return None;
    }
    let end = Local.timestamp_opt(until, 0).single()?;
    let today = Local.timestamp_opt(now, 0).single()?.date_naive();
    let time = end.format("%H:%M");
    Some(if end.date_naive() == today {
        format!("до {time}")
    } else {
        format!("до {} {}, {time}", end.day(), MONTHS[end.month0() as usize])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use NotifyKind::{Channel, Server};

    #[test]
    fn notification_rules() {
        let mut prefs = NotifyPrefs::default();
        let server = prefs.setting(Server, 1);
        let channel = prefs.setting(Channel, 2);
        let ordinary = Hit::default();
        let direct = Hit { me: true, ..ordinary };
        let reply = Hit { reply: true, ..ordinary };
        let all = Hit { all: true, ..ordinary };
        let mention = Some(Alert { mention: true });
        let message = Some(Alert { mention: false });

        assert_eq!(prefs.decide(None, 2, direct, 100), message);
        assert_eq!(prefs.decide(Some(1), 2, ordinary, 100), None);
        prefs.apply(NotifySetting { muted_until: Some(101), ..channel });
        assert_eq!(prefs.decide(None, 2, direct, 100), None);
        assert_eq!(prefs.decide(None, 2, ordinary, 101), message);
        for hit in [direct, reply, all] {
            assert_eq!(prefs.decide(Some(1), 2, hit, 100), mention);
        }
        prefs.apply(NotifySetting { suppress_everyone: true, ..server });
        assert_eq!(prefs.decide(Some(1), 2, all, 100), None);
        assert_eq!(prefs.decide(Some(1), 2, Hit { all: true, ..direct }, 100), mention);
        prefs.apply(NotifySetting { level: Some(NotifyLevel::None), ..channel });
        assert_eq!(prefs.decide(Some(1), 2, reply, 100), None);
        assert_eq!(prefs.decide(Some(1), 2, direct, 100), None);

        prefs.apply(NotifySetting { level: Some(NotifyLevel::Mentions), ..server });
        prefs.apply(NotifySetting { level: Some(NotifyLevel::All), muted_until: Some(101), ..channel });
        assert_eq!(prefs.decide(Some(1), 2, ordinary, 100), None);
        assert_eq!(prefs.decide(Some(1), 2, ordinary, 101), message);
        prefs.apply(NotifySetting { muted_until: Some(0), ..server });
        assert_eq!(prefs.decide(Some(1), 2, ordinary, 102), None);
        assert_eq!(prefs.decide(Some(1), 2, reply, 102), mention);
    }

    #[test]
    fn snapshot_and_events_replace_settings_and_track_expiry() {
        let mut prefs = NotifyPrefs::default();
        let channel = prefs.setting(Channel, 1);
        let server = prefs.setting(Server, 1);
        prefs.set_all(vec![
            NotifySetting { muted_until: Some(120), level: Some(NotifyLevel::All), ..server },
            NotifySetting { muted_until: Some(105), ..channel },
        ]);
        assert_eq!(prefs.supported, Some(true));
        assert_eq!(prefs.level(Some(1), 1), NotifyLevel::All);
        assert_eq!(prefs.next_expiry(100), Some(105));
        assert_eq!(prefs.next_expiry(105), Some(120));
        assert_eq!(prefs.channel_muted_until(Some(1), 1, 100), Some(120));
        assert_eq!(prefs.channel_muted_until(Some(1), 1, 120), None);
        prefs.apply(NotifySetting { muted_until: Some(0), ..channel });
        assert_eq!(prefs.channel_muted_until(Some(1), 1, 100), Some(0));
        assert_eq!(prefs.next_expiry(120), None);
        assert!(prefs.muted(Channel, 1, 999));
        prefs.apply(channel);
        assert!(prefs.get(Channel, 1).is_none());
        assert!(prefs.get(Server, 1).is_some());
        prefs.set_all(vec![]);
        assert!(prefs.get(Server, 1).is_none());
    }

    #[test]
    fn mute_labels_use_local_calendar() {
        let at = |day, hour| Local.with_ymd_and_hms(2026, 12, day, hour, 40, 0).unwrap().timestamp();
        let end = at(10, 18);
        assert_eq!(muted_until_text(None, end), None);
        assert_eq!(muted_until_text(Some(end), end), None);
        assert_eq!(muted_until_text(Some(0), end).as_deref(), Some("пока не включу"));
        assert_eq!(muted_until_text(Some(end), at(10, 17)).as_deref(), Some("до 18:40"));
        assert_eq!(muted_until_text(Some(end), at(9, 17)).as_deref(), Some("до 10 дек., 18:40"));
    }
}

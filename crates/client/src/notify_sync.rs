//! Настройки одной сессии. Новая сессия получает новый приёмник ответов.
use std::collections::VecDeque;
use std::sync::mpsc;

use eframe::egui;
use proto::NotifySetting;

use crate::api::{Api, ApiResult};
use crate::notify_prefs::NotifyPrefs;

enum Reply {
    Loaded(ApiResult<Option<Vec<NotifySetting>>>),
    Saved(ApiResult<()>),
}

#[derive(Default)]
pub struct NotifySync {
    pub prefs: NotifyPrefs,
    confirmed: NotifyPrefs,
    pending: VecDeque<NotifySetting>,
    refresh: bool,
    loading: bool,
    echoed: bool,
    response: Option<mpsc::Receiver<Reply>>,
    pub error: Option<String>,
}

impl NotifySync {
    pub fn reload(&mut self) {
        self.refresh = true;
    }

    pub fn on_event(&mut self, setting: NotifySetting) {
        // Снимок в пути мог быть снят до события.
        self.refresh |= self.loading;
        // Если подтверждение уже пришло через SSE, после него могло прийти
        // и более новое изменение с другого устройства. HTTP 204 его не отменяет.
        self.echoed |= self.pending.front() == Some(&setting);
        self.confirmed.supported = Some(true);
        self.confirmed.apply(setting);
        self.rebuild();
    }

    pub fn change(&mut self, setting: NotifySetting) {
        self.prefs.apply(setting.clone());
        self.pending.push_back(setting);
    }

    fn rebuild(&mut self) {
        self.prefs = self.confirmed.clone();
        for setting in &self.pending {
            self.prefs.apply(setting.clone());
        }
    }

    fn finish(&mut self, reply: Reply) {
        self.loading = false;
        match reply {
            Reply::Loaded(_) if self.refresh => return,
            Reply::Loaded(Ok(Some(rows))) => self.confirmed.set_all(rows),
            Reply::Loaded(Ok(None)) => {
                self.confirmed = NotifyPrefs::default();
                self.confirmed.supported = Some(false);
                self.pending.clear();
            }
            Reply::Loaded(Err(e)) => self.error = Some(format!("Не удалось загрузить настройки уведомлений. {}", e.explain())),
            Reply::Saved(result) => {
                let setting = self.pending.pop_front().expect("PUT без настройки");
                match result {
                    Ok(()) if !self.echoed => self.confirmed.apply(setting),
                    Ok(()) => {}
                    Err(e) => {
                        self.error = Some(format!("Не удалось сохранить настройки уведомлений. {}", e.explain()));
                        self.reload();
                    }
                }
                self.echoed = false;
            }
        }
        self.rebuild();
    }

    // Один запрос в полёте: два быстрых выбора не могут записаться в обратном порядке.
    pub fn poll(&mut self, api: &Api, rt: &tokio::runtime::Runtime, ctx: &egui::Context) {
        if let Some(rx) = &self.response {
            match rx.try_recv() {
                Ok(reply) => self.finish(reply),
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.loading = false;
                    self.pending.clear();
                    self.rebuild();
                    self.error = Some("Синхронизация настроек уведомлений прервана".into());
                }
            }
            self.response = None;
        }
        let next = self.pending.front().cloned();
        if next.is_none() {
            if !std::mem::take(&mut self.refresh) {
                return;
            }
            self.loading = true;
        }
        let (tx, rx) = mpsc::channel();
        self.response = Some(rx);
        let (api, ctx) = (api.clone(), ctx.clone());
        rt.spawn(async move {
            let reply = match next {
                Some(setting) => Reply::Saved(api.put_notify_setting(&setting).await),
                None => Reply::Loaded(api.get_notify_settings().await),
            };
            let _ = tx.send(reply);
            ctx.request_repaint();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::NotifyKind::Channel;

    fn mute(until: Option<i64>) -> NotifySetting {
        let mut row = NotifyPrefs::default().setting(Channel, 42);
        row.muted_until = until;
        row
    }

    #[test]
    fn reconnect_snapshot_cannot_undo_newer_event() {
        let mut sync = NotifySync { loading: true, ..Default::default() };
        sync.on_event(mute(Some(0)));
        sync.finish(Reply::Loaded(Ok(Some(vec![]))));
        assert!(sync.prefs.muted(Channel, 42, 100));
        assert!(sync.refresh);
    }

    #[test]
    fn latest_choice_is_visible_and_failure_rolls_back() {
        let mut sync = NotifySync::default();
        sync.change(mute(Some(0)));
        sync.change(mute(None));
        sync.on_event(mute(Some(0)));
        sync.finish(Reply::Saved(Ok(())));
        assert!(!sync.prefs.muted(Channel, 42, 100));
        sync.finish(Reply::Saved(Err(crate::api::ApiError {
            code: "network".into(), message: "Ошибка сети".into(), detail: String::new(),
        })));
        assert!(sync.prefs.muted(Channel, 42, 100));
        assert!(sync.refresh && sync.error.is_some());
    }

    #[test]
    fn delayed_http_success_preserves_later_change_from_another_device() {
        let mut sync = NotifySync::default();
        sync.change(mute(Some(0)));
        sync.on_event(mute(Some(0)));
        sync.on_event(mute(None));
        sync.finish(Reply::Saved(Ok(())));
        assert!(!sync.prefs.muted(Channel, 42, 100));
    }
}

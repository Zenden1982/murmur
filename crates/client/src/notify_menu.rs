//! Общие пункты уведомлений для серверов, текстовых каналов и личных диалогов.

use eframe::egui::{self, Align2, Response, Ui, pos2};
use egui_phosphor::{fill as phf, regular as ph};
use proto::{NotifyKind, NotifyLevel, NotifySetting};

use crate::notify_prefs::{NotifyPrefs, muted_until_text};
use crate::{kit, theme as t};

pub struct Menus<'a> {
    pub prefs: &'a NotifyPrefs,
    pub now: i64,
    pub change: &'a mut Option<NotifySetting>,
}

impl Menus<'_> {
    pub fn enabled(&self) -> bool {
        // До первого ответа нельзя заменять ещё неизвестные настройки значениями по умолчанию.
        self.prefs.supported == Some(true)
    }

    fn show(&mut self, ui: &mut Ui, kind: NotifyKind, id: i64, dm: bool) {
        if let Some(setting) = notify_menu(ui, self.prefs.setting(kind, id), dm, self.now) {
            *self.change = Some(setting);
            ui.close();
        }
    }

    pub fn channel(&mut self, ui: &mut Ui, id: i64) {
        self.show(ui, NotifyKind::Channel, id, false);
    }

    fn tip(&self, kind: NotifyKind, id: i64) -> Option<String> {
        let text = muted_until_text(self.prefs.get(kind, id)?.muted_until, self.now)?;
        Some(format!("Заглушено {text}"))
    }

    pub fn rail_tip<'a>(&self, kind: NotifyKind, id: i64, name: &'a str) -> std::borrow::Cow<'a, str> {
        match self.tip(kind, id) {
            Some(tip) => format!("{name}\n{tip}").into(),
            None => name.into(),
        }
    }

    pub fn rail(&mut self, ui: &Ui, resp: &Response, kind: NotifyKind, id: i64) {
        if !self.enabled() {
            return;
        }
        let dm = kind == NotifyKind::Channel;
        if self.prefs.muted(kind, id, self.now) {
            let center = pos2(resp.rect.right() - 5.0, resp.rect.bottom() - 5.0);
            ui.painter().circle_filled(center, 10.0, t::p().rail);
            ui.painter().text(center, Align2::CENTER_CENTER, phf::BELL_SLASH, t::icon_fill(14.0), t::p().text_muted);
        }
        // При новом сообщении диалог может переехать на другую строку с открытым меню.
        egui::Popup::context_menu(resp).id(ui.id().with(("rail-notify", dm, id))).show(|ui| self.show(ui, kind, id, dm));
    }

    pub fn dm_row(&mut self, ui: &Ui, resp: &Response, id: i64) {
        if !self.enabled() {
            return;
        }
        if let Some(tip) = self.tip(NotifyKind::Channel, id) {
            let center = pos2(resp.rect.right() - 18.0, resp.rect.center().y);
            ui.painter().text(center, Align2::CENTER_CENTER, phf::BELL_SLASH, t::icon_fill(16.0), t::p().text_muted);
            resp.clone().on_hover_text(tip);
        }
        egui::Popup::context_menu(resp).id(ui.id().with(("dm-notify", id))).show(|ui| self.show(ui, NotifyKind::Channel, id, true));
    }
}

fn submenu(ui: &mut Ui, icon: &str, label: &str, draw: impl FnOnce(&mut Ui)) {
    let item = kit::menu_item(ui, icon, label, false);
    ui.painter().text(pos2(item.rect.right() - 14.0, item.rect.center().y), Align2::CENTER_CENTER, ph::CARET_RIGHT, t::font(14.0), t::p().text_muted);
    egui::containers::menu::SubMenu::new().show(ui, &item, |ui| {
        ui.set_width(180.0);
        draw(ui);
    });
}

fn notify_menu(ui: &mut Ui, mut setting: NotifySetting, dm: bool, now: i64) -> Option<NotifySetting> {
    let server = setting.kind == NotifyKind::Server;
    let mut changed = false;
    ui.set_width(210.0);
    if let Some(text) = muted_until_text(setting.muted_until, now) {
        if kit::menu_item(ui, phf::BELL, "Включить звук", false).clicked() {
            setting.muted_until = None;
            changed = true;
        }
        ui.label(egui::RichText::new(text).font(t::font(12.5)).color(t::p().text_muted));
    } else {
        submenu(ui, phf::BELL_SLASH, "Заглушить", |ui| {
            for (label, minutes) in [("15 мин", 15), ("1 ч", 60), ("8 ч", 480), ("24 ч", 1440), ("Пока не включу", 0)] {
                if kit::menu_item(ui, phf::CLOCK, label, false).clicked() {
                    setting.muted_until = Some(if minutes == 0 { 0 } else { now + minutes * 60 });
                    changed = true;
                }
            }
        });
    }
    if !dm {
        submenu(ui, phf::BELL, "Уведомления", |ui| {
            let current = setting.level.or(server.then_some(NotifyLevel::Mentions));
            for (label, level) in [
                ("Как на сервере", None),
                ("Все", Some(NotifyLevel::All)),
                ("Упоминания", Some(NotifyLevel::Mentions)),
                ("Ничего", Some(NotifyLevel::None)),
            ] {
                if server && level.is_none() {
                    continue;
                }
                let selected = current == level;
                if kit::menu_item(ui, if selected { phf::CHECK } else { "" }, label, false).clicked() && !selected {
                    setting.level = level;
                    changed = true;
                }
            }
        });
    }
    if server && ui.checkbox(&mut setting.suppress_everyone, "Не будить @все").changed() {
        changed = true;
    }
    changed.then_some(setting)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Context, Event, FullOutput, PointerButton, Pos2, RawInput, Rect, Sense, Shape, vec2};

    fn text(out: &FullOutput, label: &str) -> Option<Pos2> {
        out.shapes.iter().find_map(|s| match &s.shape {
            Shape::Text(t) if t.galley.text() == label => Some(t.pos + t.galley.rect.center().to_vec2()),
            _ => None,
        })
    }

    #[test]
    fn context_menu_respects_target_and_applies_choice() {
        for (kind, supported, choice) in [
            (NotifyKind::Channel, false, ""),
            (NotifyKind::Channel, true, "15 мин"),
            (NotifyKind::Server, true, "15 мин"),
            (NotifyKind::Server, true, "Все"),
            (NotifyKind::Channel, true, "Как на сервере"),
            (NotifyKind::Channel, true, "Пока не включу"),
        ] {
            let channel = matches!(choice, "Как на сервере" | "Пока не включу");
            let ctx = Context::default();
            t::install_for_test(&ctx);
            let mut prefs = NotifyPrefs::default();
            prefs.supported = Some(supported);
            if channel {
                prefs.apply(NotifySetting { level: Some(NotifyLevel::None), ..prefs.setting(kind, 42) });
            }
            let mut change = None;
            let mut frames = |mut events| {
                let mut out = FullOutput::default();
                for _ in 0..4 {
                    let input = RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 500.0))),
                        events: std::mem::take(&mut events),
                        ..Default::default()
                    };
                    out = ctx.run_ui(input, |ui| {
                        let (_, resp) = ui.allocate_exact_size(vec2(44.0, 44.0), Sense::click());
                        let mut menus = Menus { prefs: &prefs, now: 100, change: &mut change };
                        if channel {
                            egui::Popup::context_menu(&resp).show(|ui| menus.channel(ui, 42));
                        } else {
                            menus.rail(ui, &resp, kind, 42);
                        }
                    });
                    out.textures_delta.clear();
                }
                out
            };
            let button = |pos, button, pressed| Event::PointerButton { pos, button, pressed, modifiers: Default::default() };
            let icon = pos2(22.0, 22.0);
            frames(vec![Event::PointerMoved(icon)]);
            frames(vec![button(icon, PointerButton::Secondary, true)]);
            let out = frames(vec![button(icon, PointerButton::Secondary, false)]);
            assert_eq!(text(&out, "Заглушить").is_some(), supported);
            assert_eq!(text(&out, "Уведомления").is_some(), kind == NotifyKind::Server || channel);
            if !supported {
                continue;
            }
            let levels = matches!(choice, "Все" | "Как на сервере");
            let menu = if levels { "Уведомления" } else { "Заглушить" };
            let out = frames(vec![Event::PointerMoved(text(&out, menu).unwrap())]);
            let item = text(&out, choice).expect("открыто подменю");
            assert_eq!(text(&out, "Как на сервере").is_some(), levels && channel);
            frames(vec![Event::PointerMoved(item)]);
            frames(vec![button(item, PointerButton::Primary, true)]);
            frames(vec![button(item, PointerButton::Primary, false)]);
            let mut expected = prefs.setting(kind, 42);
            match choice {
                "Все" => expected.level = Some(NotifyLevel::All),
                "Как на сервере" => expected.level = None,
                "Пока не включу" => expected.muted_until = Some(0),
                _ => expected.muted_until = Some(100 + 15 * 60),
            }
            assert_eq!(change, Some(expected));
        }
    }
}

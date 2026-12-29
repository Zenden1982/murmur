//! Окно в окне: выбор потока, таймер и расчёт геометрии без вызовов ОС.

use eframe::egui::{Pos2, Rect, Vec2, pos2, vec2};

use std::collections::HashSet;
use std::time::{Duration, Instant};

const PIP_AWAY: Duration = Duration::from_millis(1500);

pub const WINDOW_MIN: [f32; 2] = [240.0, 135.0];

/// Все координаты в пунктах целевого экрана. Если размер кадра несовместим
/// с минимумом окна, остаются поля, само видео вписывает fit_rect.
pub fn placement(work: Rect, pos: Option<Pos2>, width: f32, aspect: f32, window: bool) -> Rect {
    let (min_w, min_h, max_w) = if window { (WINDOW_MIN[0], WINDOW_MIN[1], 960.0) } else { (200.0, 80.0, 720.0) };
    let w = width.clamp(min_w, max_w).min((work.height() / aspect).floor().max(min_w)).min(work.width());
    let size = vec2(w, (w * aspect).round().max(min_h).min(work.height()));
    let pos = pos.unwrap_or_else(|| pos2(work.right() - size.x - 24.0, work.bottom() - size.y - 24.0));
    Rect::from_min_size(pos.clamp(work.min, (work.max - size).max(work.min)), size)
}

#[derive(Default, Debug)]
pub struct Correction {
    last: Option<(Vec2, Vec2)>,
}

impl Correction {
    /// Не запрашивать на каждом кадре размер или позицию, отклонённые ОС.
    pub fn needed(&mut self, actual: Vec2, target: Vec2) -> bool {
        if (actual - target).abs().max_elem() <= 1.5 {
            self.last = None;
            return false;
        }
        let request = (actual.round(), target.round());
        self.last.replace(request) != Some(request)
    }
}

/// Не переключать показанный стрим чаще этого (секунды), чтобы картинка не мигала от каждой реплики.
pub const SWITCH_MIN: f64 = 3.5;

/// Участник звонка, как его видит выбор стрима.
#[derive(Debug, Clone, Copy)]
pub struct PeerInfo<'a> {
    pub identity: &'a str,
    pub speaking: bool,
    pub streaming: bool,
}

#[derive(Debug, Default)]
pub struct Pip {
    away: Option<Instant>,
    window: bool,
    pub resize: Correction,
    pub reposition: Correction,
    pub previous_width: Option<f32>,
    shown: Option<String>,
    /// Когда (секунды) показанный стрим выбран.
    since: f64,
    pinned: Option<String>,
    dismissed: bool,
    /// Включено вручную кнопкой на плитке: показывать, даже если стрим виден на сцене.
    forced: bool,
}

impl Pip {
    /// Работает и в logic-only, где время egui остаётся от последнего кадра.
    pub fn tick(&mut self, now: Instant, inactive: bool, watching: bool, auto: bool) -> Option<Duration> {
        if !inactive || !watching || self.dismissed || !(auto || self.forced) {
            self.return_to_main();
            return None;
        }
        let elapsed = now.duration_since(*self.away.get_or_insert(now));
        self.window = elapsed >= PIP_AWAY;
        (!self.window).then(|| PIP_AWAY - elapsed)
    }

    pub fn window(&self) -> bool {
        self.window
    }

    pub fn return_to_main(&mut self) {
        self.away = None;
        self.window = false;
        self.resize = Correction::default();
        self.reposition = Correction::default();
        self.previous_width = None;
    }

    /// Какой из просматриваемых стримов показывать сейчас (None — никакой не смотрим).
    pub fn pick(&mut self, now: f64, watching: &[String], peers: &[PeerInfo]) -> Option<String> {
        if self.pinned.as_ref().is_some_and(|p| !watching.contains(p)) {
            self.pinned = None;
        }
        if let Some(p) = &self.pinned {
            if self.shown.as_ref() != Some(p) {
                self.shown = Some(p.clone());
                self.since = now;
            }
            return self.shown.clone();
        }
        if watching.is_empty() {
            self.shown = None;
            self.forced = false;
            return None;
        }
        let speaker = peers.iter().find(|p| p.speaking && p.streaming && watching.contains(&p.identity.to_string())).map(|p| p.identity.to_string());
        let current_ok = self.shown.as_ref().is_some_and(|s| watching.contains(s));
        if !current_ok {
            // показанный стрим закончился (или показа ещё не было) — выбрать сразу, без выдержки
            self.shown = speaker.or_else(|| watching.first().cloned());
            self.since = now;
        } else if let Some(c) = speaker
            && self.shown.as_ref() != Some(&c)
            && now - self.since >= SWITCH_MIN
        {
            self.shown = Some(c);
            self.since = now;
        }
        self.shown.clone()
    }

    /// Закрепить показанный стрим (None — снять).
    pub fn pin(&mut self, identity: Option<String>) {
        self.pinned = identity;
    }

    pub fn pinned(&self) -> Option<&str> {
        self.pinned.as_deref()
    }

    /// Крестик на плеере: не показывать до `reset`.
    pub fn dismiss(&mut self) {
        self.dismissed = true;
        self.forced = false;
    }

    /// Начали смотреть новый стрим или заново вошли в звонок.
    pub fn reset(&mut self) {
        self.dismissed = false;
    }

    /// Кнопка «Окно в окне» на плитке: показать плеер сейчас.
    pub fn force(&mut self) {
        self.forced = true;
        self.dismissed = false;
    }

    pub fn forced(&self) -> bool {
        self.forced
    }

    /// Вернулись на сцену: ручной показ больше не нужен.
    pub fn force_off(&mut self) {
        self.forced = false;
    }

    /// Нужен ли плеер: выбранный стрим не нарисован на сцене (`drawn`), плеер не закрыт крестиком; вручную — всегда.
    pub fn wanted(&self, picked: &str, drawn: &HashSet<String>) -> bool {
        !self.dismissed && (self.forced || !drawn.contains(picked))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }
    fn p<'a>(identity: &'a str, speaking: bool, streaming: bool) -> PeerInfo<'a> {
        PeerInfo { identity, speaking, streaming }
    }

    #[test]
    fn one_stream_always_shown() {
        let mut pip = Pip::default();
        assert_eq!(pip.pick(0.0, &w(&["a"]), &[p("a", false, true), p("b", true, false)]), Some("a".into()));
        assert_eq!(pip.pick(100.0, &w(&["a"]), &[p("b", true, false)]), Some("a".into()));
    }

    #[test]
    fn pip_resize_respects_minimum_and_stops_repeating_refused_size() {
        let work = Rect::from_min_size(Pos2::ZERO, vec2(1920.0, 1032.0));
        let wide = placement(work, None, 240.0, 9.0 / 21.0, true);
        assert_eq!(wide.size(), vec2(240.0, 135.0));
        let mut correction = Correction::default();
        let actual = vec2(400.0, 200.0);
        let target = placement(work, None, 400.0, 9.0 / 21.0, true).size();
        assert_eq!(target, vec2(400.0, 171.0));
        assert!(correction.needed(actual, target));
        for _ in 0..100 {
            assert!(!correction.needed(actual, target));
        }
        let next = vec2(400.0, 225.0);
        assert!(correction.needed(actual, next));
        assert!(!correction.needed(vec2(400.0, 224.5), next));
        assert!(correction.needed(actual, next));
    }

    #[test]
    fn pip_fits_portrait_landscape_and_disconnected_monitor() {
        for ppp in [1.0, 1.5] {
            for origin in [-1920.0, 0.0, 1920.0] {
                let work = Rect::from_min_size(pos2(origin / ppp, 40.0 / ppp), vec2(1920.0, 1040.0) / ppp);
                for aspect in [16.0 / 9.0, 9.0 / 16.0, 9.0 / 21.0] {
                    let r = placement(work, Some(pos2(-4000.0, 3000.0)), 960.0, aspect, true);
                    assert!(work.expand(0.01).contains_rect(r));
                    assert_eq!(r, placement(work, Some(r.min), 960.0, aspect, true));
                    assert!((r.width() * aspect - r.height()).abs() <= 1.0);
                }
            }
        }
        let work = Rect::from_min_max(pos2(4.0, 4.0), pos2(876.0, 556.0));
        let panel = placement(work, Some(pos2(800.0, 400.0)), 720.0, 16.0 / 9.0, false);
        assert!(work.contains_rect(panel));
        assert!(panel.width() >= 200.0);
    }

    #[test]
    fn pip_deadline_survives_logic_only_and_resets_on_return() {
        let ctx = eframe::egui::Context::default();
        let mut input = eframe::egui::RawInput::default();
        input.viewports.get_mut(&input.viewport_id).unwrap().minimized = Some(true);
        let start = Instant::now();
        let mut pip = Pip::default();
        for elapsed in [Duration::ZERO, PIP_AWAY - Duration::from_millis(1), PIP_AWAY, PIP_AWAY * 2] {
            let _ = ctx.run_logic(&input, |ctx| {
                let hidden = ctx.input(|i| i.viewport().visible() == Some(false));
                let wait = pip.tick(start + elapsed, hidden, true, true);
                assert_eq!(pip.window(), elapsed >= PIP_AWAY);
                assert_eq!(wait, (elapsed < PIP_AWAY).then(|| PIP_AWAY - elapsed));
            });
        }
        let now = start + PIP_AWAY * 3;
        pip.tick(now, false, true, true);
        assert!(!pip.window());
        assert_eq!(pip.tick(now, true, true, true), Some(PIP_AWAY));
        pip.tick(now + PIP_AWAY, true, false, true);
        assert!(!pip.window());
    }

    #[test]
    fn pip_manual_close_and_disabled_auto_survive_background_ticks() {
        let mut pip = Pip::default();
        let start = Instant::now();
        assert_eq!(pip.tick(start, true, true, false), None);
        assert!(!pip.window());
        pip.force();
        pip.tick(start, true, true, false);
        pip.tick(start + PIP_AWAY, true, true, false);
        assert!(pip.window());
        pip.dismiss();
        for i in 2..6 {
            assert_eq!(pip.tick(start + PIP_AWAY * i, true, true, true), None);
            assert!(!pip.window());
        }
        pip.reset();
        assert_eq!(pip.tick(start + PIP_AWAY * 6, true, true, true), Some(PIP_AWAY));
    }

    #[test]
    fn nothing_watched_nothing_shown() {
        let mut pip = Pip::default();
        assert_eq!(pip.pick(0.0, &w(&[]), &[]), None);
    }

    #[test]
    fn speaker_with_stream_wins() {
        let mut pip = Pip::default();
        let peers = [p("a", false, true), p("b", true, true)];
        assert_eq!(pip.pick(0.0, &w(&["a", "b"]), &peers), Some("b".into()));
    }

    #[test]
    fn no_switch_before_min_interval() {
        let mut pip = Pip::default();
        let watching = w(&["a", "b"]);
        assert_eq!(pip.pick(0.0, &watching, &[p("a", true, true), p("b", false, true)]), Some("a".into()));
        let b_speaks = [p("a", false, true), p("b", true, true)];
        assert_eq!(pip.pick(SWITCH_MIN - 0.1, &watching, &b_speaks), Some("a".into()));
        assert_eq!(pip.pick(SWITCH_MIN + 0.1, &watching, &b_speaks), Some("b".into()));
    }

    #[test]
    fn speaker_without_stream_keeps_last() {
        let mut pip = Pip::default();
        let watching = w(&["a", "b"]);
        assert_eq!(pip.pick(0.0, &watching, &[p("b", true, true)]), Some("b".into()));
        assert_eq!(pip.pick(10.0, &watching, &[p("a", false, true), p("c", true, false)]), Some("b".into()));
    }

    #[test]
    fn nobody_spoke_takes_first_watched() {
        let mut pip = Pip::default();
        assert_eq!(pip.pick(0.0, &w(&["x", "y"]), &[p("x", false, true), p("y", false, true)]), Some("x".into()));
    }

    #[test]
    fn ended_stream_switches_immediately() {
        let mut pip = Pip::default();
        assert_eq!(pip.pick(0.0, &w(&["a", "b"]), &[]), Some("a".into()));
        // a закончился через 0,5 с — выдержка не нужна
        assert_eq!(pip.pick(0.5, &w(&["b"]), &[]), Some("b".into()));
        assert_eq!(pip.pick(0.6, &w(&[]), &[]), None);
    }

    #[test]
    fn two_speakers_do_not_flicker() {
        let mut pip = Pip::default();
        let watching = w(&["a", "b"]);
        let both = [p("a", true, true), p("b", true, true)];
        let first = pip.pick(0.0, &watching, &both);
        // оба говорят — выбор остаётся тем же, пока не пройдёт выдержка, и дальше не прыгает без причины
        for i in 1..100 {
            let cur = pip.pick(i as f64 * 0.1, &watching, &both);
            assert!(cur.is_some());
        }
        assert_eq!(first, Some("a".into()));
        assert_eq!(pip.pick(10.0, &watching, &both), Some("a".into()));
    }

    #[test]
    fn pin_overrides_and_drops_when_gone() {
        let mut pip = Pip::default();
        let watching = w(&["a", "b"]);
        pip.pin(Some("a".into()));
        assert_eq!(pip.pick(0.0, &watching, &[p("b", true, true)]), Some("a".into()));
        assert_eq!(pip.pick(20.0, &watching, &[p("b", true, true)]), Some("a".into()));
        // закреплённый пропал — закрепление снято, работает обычное правило
        assert_eq!(pip.pick(21.0, &w(&["b"]), &[p("b", true, true)]), Some("b".into()));
        assert_eq!(pip.pinned(), None);
    }

    #[test]
    fn dismissed_hides_until_reset() {
        let mut pip = Pip::default();
        let drawn = HashSet::new();
        assert!(pip.wanted("a", &drawn));
        pip.dismiss();
        assert!(!pip.wanted("a", &drawn));
        pip.reset();
        assert!(pip.wanted("a", &drawn));
    }

    #[test]
    fn wanted_false_when_drawn_on_scene() {
        let pip = Pip::default();
        let drawn: HashSet<String> = ["a".to_string()].into();
        assert!(!pip.wanted("a", &drawn));
        assert!(pip.wanted("b", &drawn));
    }

    #[test]
    fn forced_shows_even_when_drawn_and_dismiss_cancels_it() {
        let mut pip = Pip::default();
        let drawn: HashSet<String> = ["a".to_string()].into();
        pip.force();
        assert!(pip.wanted("a", &drawn));
        pip.dismiss();
        assert!(!pip.wanted("a", &drawn));
    }
}

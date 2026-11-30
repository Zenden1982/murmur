//! Рисование поверх трансляции: линии всех рисующих («доска»), время жизни и лимиты.
//! Чистая логика: время передаётся снаружи, кто имеет право рисовать — решает `engine`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::proto::{DrawOp, Pt};

/// Сколько линия видна после того, как её закончили.
pub const LIFE: Duration = Duration::from_secs(5);
/// Сколько потом исчезает.
pub const FADE: Duration = Duration::from_millis(500);
/// Открытая линия без сообщений считается законченной.
const STALE: Duration = Duration::from_secs(15);
/// Сообщений в секунду от одного рисующего («закончить» и «стереть» — вне лимита).
const MAX_PER_SEC: u32 = 60;
pub const MAX_POINTS: usize = 2000;
const MAX_STROKES: usize = 100;
/// Точек во всех линиях одного рисующего: больше — вытесняются его старые линии (иначе картинку можно «завалить»).
pub const MAX_AUTHOR_POINTS: usize = 20_000;

static VERSION: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct Stroke {
    pub id: u32,
    /// Не исчезает сама.
    pub keep: bool,
    pub pts: Vec<Pt>,
    pub ended: Option<Instant>,
    touched: Instant,
}

impl Stroke {
    /// Непрозрачность 0..=1.
    pub fn alpha(&self, now: Instant) -> f32 {
        match self.ended {
            Some(end) if !self.keep => {
                let gone = now.saturating_duration_since(end).saturating_sub(LIFE);
                (1.0 - gone.as_secs_f32() / FADE.as_secs_f32()).clamp(0.0, 1.0)
            }
            _ => 1.0,
        }
    }
}

/// Снимок доски для рисования; сравнивается только по версии (она уникальна для всех досок).
#[derive(Debug, Clone, Default)]
pub struct DrawView {
    pub version: u64,
    /// (identity рисующего, линия) — в порядке рисования у каждого.
    pub strokes: Vec<(String, Arc<Stroke>)>,
}

impl PartialEq for DrawView {
    fn eq(&self, o: &Self) -> bool {
        self.version == o.version
    }
}

#[derive(Debug, Default)]
struct Author {
    strokes: VecDeque<Arc<Stroke>>,
    /// Начало текущей секунды и число сообщений в ней.
    rate: Option<(Instant, u32)>,
}

impl Author {
    fn allow(&mut self, now: Instant) -> bool {
        let (start, n) = match self.rate {
            Some((start, n)) if now.saturating_duration_since(start) < Duration::from_secs(1) => (start, n),
            _ => (now, 0),
        };
        if n >= MAX_PER_SEC {
            return false;
        }
        self.rate = Some((start, n + 1));
        true
    }

    /// Открытой может быть только последняя линия.
    fn open(&mut self) -> Option<&mut Stroke> {
        self.strokes.back_mut().filter(|s| s.ended.is_none()).map(Arc::make_mut)
    }

    /// Уместиться в общий предел точек (последняя линия остаётся всегда).
    fn trim(&mut self) {
        let mut total: usize = self.strokes.iter().map(|s| s.pts.len()).sum();
        while total > MAX_AUTHOR_POINTS && self.strokes.len() > 1 {
            total -= self.strokes.pop_front().map_or(0, |s| s.pts.len());
        }
    }

    fn end_open(&mut self, now: Instant) -> bool {
        self.open().map(|s| s.ended = Some(now)).is_some()
    }
}

/// Линии на одной трансляции. Все методы, меняющие доску, возвращают «изменилось».
#[derive(Debug, Default)]
pub struct Board {
    authors: BTreeMap<String, Author>,
    version: u64,
}

impl Board {
    fn changed(&mut self, yes: bool) -> bool {
        if yes {
            self.version = VERSION.fetch_add(1, Ordering::Relaxed);
        }
        yes
    }

    pub fn apply(&mut self, who: &str, op: &DrawOp, now: Instant) -> bool {
        let yes = match op {
            DrawOp::Start { id, keep, p } => {
                let a = self.authors.entry(who.to_string()).or_default();
                let ok = a.allow(now);
                if ok {
                    a.end_open(now);
                    a.strokes.push_back(Arc::new(Stroke { id: *id, keep: *keep, pts: vec![*p], ended: None, touched: now }));
                    if a.strokes.len() > MAX_STROKES {
                        a.strokes.pop_front();
                    }
                    a.trim();
                }
                ok
            }
            DrawOp::Points { id, p } => self.authors.get_mut(who).is_some_and(|a| {
                if !a.allow(now) {
                    return false;
                }
                let Some(s) = a.open().filter(|s| s.id == *id) else { return false };
                s.touched = now;
                let room = MAX_POINTS.saturating_sub(s.pts.len());
                s.pts.extend(p.iter().take(room));
                a.trim();
                room > 0
            }),
            DrawOp::End { id } => self
                .authors
                .get_mut(who)
                .is_some_and(|a| a.open().is_some_and(|s| s.id == *id) && a.end_open(now)),
            DrawOp::Clear => return self.clear_user(who),
            DrawOp::Ping | DrawOp::HostClear => false,
        };
        self.changed(yes)
    }

    /// Точка своей линии: сразу, без лимита частоты (он — для чужих сообщений).
    pub fn push_point(&mut self, who: &str, id: u32, p: Pt, now: Instant) -> bool {
        let yes = self.authors.get_mut(who).is_some_and(|a| {
            let Some(s) = a.open().filter(|s| s.id == id) else { return false };
            s.touched = now;
            let room = s.pts.len() < MAX_POINTS;
            if room {
                s.pts.push(p);
                a.trim();
            }
            room
        });
        self.changed(yes)
    }

    pub fn clear(&mut self) -> bool {
        self.retain(|_| false)
    }

    pub fn clear_user(&mut self, who: &str) -> bool {
        self.retain(|w| w != who)
    }

    /// Оставить линии только тех, для кого `keep` вернул true. Счётчики частоты остаются.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) -> bool {
        let mut yes = false;
        for (who, a) in &mut self.authors {
            if !a.strokes.is_empty() && !keep(who) {
                a.strokes.clear();
                yes = true;
            }
        }
        self.changed(yes)
    }

    /// Закончить открытую линию (новая сессия рисующего).
    pub fn end_open(&mut self, who: &str, now: Instant) -> bool {
        let yes = self.authors.get_mut(who).is_some_and(|a| a.end_open(now));
        self.changed(yes)
    }

    /// Закончить брошенные линии, убрать исчезнувшие.
    pub fn tick(&mut self, now: Instant) -> bool {
        let mut yes = false;
        for a in self.authors.values_mut() {
            if a.strokes.back().is_some_and(|s| s.ended.is_none() && now.saturating_duration_since(s.touched) > STALE) {
                yes |= a.end_open(now);
            }
            let before = a.strokes.len();
            a.strokes.retain(|s| s.alpha(now) > 0.0);
            yes |= a.strokes.len() != before;
        }
        self.authors.retain(|_, a| {
            !a.strokes.is_empty() || a.rate.is_some_and(|(t, _)| now.saturating_duration_since(t) < Duration::from_secs(1))
        });
        self.changed(yes)
    }

    pub fn is_empty(&self) -> bool {
        self.authors.values().all(|a| a.strokes.is_empty())
    }

    pub fn view(&self) -> DrawView {
        let strokes = self.authors.iter().flat_map(|(w, a)| a.strokes.iter().map(move |s| (w.clone(), s.clone()))).collect();
        DrawView { version: self.version, strokes }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }
    fn start(id: u32, keep: bool) -> DrawOp {
        DrawOp::Start { id, keep, p: (1, 1) }
    }
    fn pts(id: u32, n: usize) -> DrawOp {
        DrawOp::Points { id, p: vec![(2, 2); n] }
    }

    #[test]
    fn fades_after_5s() {
        let t0 = Instant::now();
        let mut b = Board::default();
        assert!(b.apply("a", &start(1, false), t0));
        assert!(b.apply("a", &DrawOp::End { id: 1 }, t0));
        let s = b.view().strokes[0].1.clone();
        assert_eq!(s.alpha(at(t0, 4900)), 1.0);
        assert!((s.alpha(at(t0, 5250)) - 0.5).abs() < 0.01);
        assert_eq!(s.alpha(at(t0, 5500)), 0.0);
        assert!(!b.tick(at(t0, 5400)));
        assert!(b.tick(at(t0, 5501)));
        assert!(b.is_empty());
    }

    #[test]
    fn open_and_kept_stay() {
        let t0 = Instant::now();
        let mut b = Board::default();
        b.apply("a", &start(1, true), t0);
        b.apply("a", &DrawOp::End { id: 1 }, t0);
        b.apply("b", &start(1, false), t0);
        for s in 1..=60 {
            b.apply("b", &pts(1, 1), at(t0, s * 1000));
            b.tick(at(t0, s * 1000));
        }
        assert_eq!(b.view().strokes.len(), 2);
        assert!(b.view().strokes.iter().all(|(_, s)| s.alpha(at(t0, 60_000)) == 1.0));
    }

    #[test]
    fn stale_open_line_ends_after_15s() {
        let t0 = Instant::now();
        let mut b = Board::default();
        b.apply("a", &start(1, false), t0);
        assert!(!b.tick(at(t0, 14_900)));
        assert!(b.tick(at(t0, 15_100)));
        assert!(b.view().strokes[0].1.ended.is_some());
        assert!(!b.apply("a", &pts(1, 1), at(t0, 15_200)), "законченная линия не продолжается");
        assert!(b.tick(at(t0, 20_700)));
        assert!(b.is_empty());
    }

    #[test]
    fn message_rate_limited_except_end_and_clear() {
        let t0 = Instant::now();
        let mut b = Board::default();
        b.apply("a", &start(1, true), t0);
        for _ in 0..59 {
            assert!(b.apply("a", &pts(1, 1), t0));
        }
        assert!(!b.apply("a", &pts(1, 1), t0), "61-е сообщение за секунду");
        assert!(b.apply("b", &start(1, true), t0), "лимит — на каждого");
        assert!(b.apply("a", &DrawOp::End { id: 1 }, t0));
        assert!(b.apply("a", &DrawOp::Clear, t0));
        assert!(b.apply("a", &start(2, true), at(t0, 1000)), "новая секунда");
    }

    #[test]
    fn points_per_line_limited() {
        let t0 = Instant::now();
        let mut b = Board::default();
        b.apply("a", &start(1, true), t0);
        for i in 0..50 {
            b.apply("a", &pts(1, 48), at(t0, i * 100));
        }
        assert_eq!(b.view().strokes[0].1.pts.len(), 2000);
    }

    #[test]
    fn oldest_line_dropped_at_100() {
        let t0 = Instant::now();
        let mut b = Board::default();
        for id in 1..=101u32 {
            b.apply("a", &start(id, true), at(t0, id as u64 * 50));
        }
        let v = b.view();
        assert_eq!(v.strokes.len(), 100);
        assert_eq!(v.strokes[0].1.id, 2);
    }

    /// Общий предел точек одного рисующего: старые линии вытесняются, новая остаётся.
    #[test]
    fn author_point_budget() {
        let t0 = Instant::now();
        let mut b = Board::default();
        let mut ms = 0;
        for id in 1..=15u32 {
            b.apply("a", &start(id, true), at(t0, ms));
            for _ in 0..41 {
                ms += 25;
                b.apply("a", &pts(id, 48), at(t0, ms));
            }
        }
        let v = b.view();
        let total: usize = v.strokes.iter().map(|(_, s)| s.pts.len()).sum();
        assert!(total <= MAX_AUTHOR_POINTS && total > MAX_AUTHOR_POINTS / 2, "{total}");
        assert_eq!(v.strokes.last().unwrap().1.id, 15);
        // своя линия — по тем же правилам
        let last = v.strokes.last().unwrap().1.pts.len();
        for i in 0..(MAX_POINTS - last) {
            b.push_point("a", 15, (i as u16, 9), at(t0, ms));
        }
        assert!(b.view().strokes.iter().map(|(_, s)| s.pts.len()).sum::<usize>() <= MAX_AUTHOR_POINTS);
    }

    #[test]
    fn clear_only_own() {
        let t0 = Instant::now();
        let mut b = Board::default();
        b.apply("a", &start(1, true), t0);
        b.apply("b", &start(1, true), t0);
        assert!(b.apply("a", &DrawOp::Clear, t0));
        let v = b.view();
        assert_eq!(v.strokes.len(), 1);
        assert_eq!(v.strokes[0].0, "b");
        assert!(!b.clear_user("a"));
        assert!(b.retain(|w| w == "a"));
        assert!(b.is_empty());
        assert!(!b.clear());
    }

    #[test]
    fn points_after_clear_ignored() {
        let t0 = Instant::now();
        let mut b = Board::default();
        b.apply("a", &start(1, true), t0);
        b.clear();
        assert!(!b.apply("a", &pts(1, 3), t0));
        assert!(!b.apply("a", &DrawOp::End { id: 1 }, t0));
        assert!(b.is_empty());
    }

    /// Стирание не обнуляет лимит частоты (иначе его обходили бы, чередуя линии и «стереть»).
    #[test]
    fn clear_keeps_rate_limit() {
        let t0 = Instant::now();
        let mut b = Board::default();
        for id in 0..60 {
            b.apply("a", &start(id, true), t0);
        }
        b.apply("a", &DrawOp::Clear, t0);
        assert!(!b.apply("a", &start(99, true), t0));
    }

    #[test]
    fn start_ends_previous() {
        let t0 = Instant::now();
        let mut b = Board::default();
        b.apply("a", &start(1, false), t0);
        b.apply("a", &start(2, false), t0);
        let v = b.view();
        assert!(v.strokes[0].1.ended.is_some());
        assert!(v.strokes[1].1.ended.is_none());
        assert!(b.end_open("a", t0));
        assert!(!b.end_open("a", t0));
    }

    #[test]
    fn ping_and_host_clear_change_nothing() {
        let t0 = Instant::now();
        let mut b = Board::default();
        b.apply("a", &start(1, true), t0);
        assert!(!b.apply("a", &DrawOp::Ping, t0));
        assert!(!b.apply("a", &DrawOp::HostClear, t0));
        assert!(!b.is_empty());
    }

    #[test]
    fn view_version_unique_across_boards() {
        let t0 = Instant::now();
        let (mut a, mut b) = (Board::default(), Board::default());
        a.apply("x", &start(1, true), t0);
        b.apply("x", &start(1, true), t0);
        assert_ne!(a.view(), b.view());
        let v = a.view();
        assert_eq!(v, a.view());
        a.apply("x", &pts(1, 1), t0);
        assert_ne!(v, a.view());
        assert_eq!(v.strokes[0].1.pts.len(), 1, "старый вид не меняется");
    }
}

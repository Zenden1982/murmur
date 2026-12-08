//! Управление трансляцией в голосовом движке: автоматы + хуки + окно указки + ввод; наружу — сообщения для LiveKit и вид для UI.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

use super::draw::{Board, DrawView, MAX_POINTS};
use super::draw_overlay::{DrawOverlay, DrawSurface};
use super::geom::{from_norm, to_absolute};
use super::guest::{GuestAccess, GuestPhase};
use super::hooks::{HookEvent, Hooks};
use super::host::{HostAccess, HostOut, Verdict};
use super::inject::{self, Blocked, Injector, Target};
use super::keys::Held;
use super::overlay::{Overlay, OverlayPointer};
use super::proto::{self, DrawMsg, DrawOp, InMsg, InputEv, Level, MAX_BATCH, Pt, PtrMsg, RcMsg, Session, StateEntry};

/// Указка — не чаще (≈60 Гц).
const PTR_EVERY: Duration = Duration::from_millis(16);
/// Управляющий стоит на месте — всё равно напоминает о себе (у стримера пауза через 3 с тишины).
const HEARTBEAT: Duration = Duration::from_millis(1000);
/// Точки линии уходят пачками не чаще.
const DRAW_EVERY: Duration = Duration::from_millis(33);
/// Точки ближе друг к другу не добавляем (≈1 px на экране 2K; единицы — 1/65535 картинки).
const MIN_STEP: u16 = 25;
/// Повтор `State` зрителям, пока доступ есть.
const STATE_RESEND: Duration = Duration::from_secs(3);
/// Подсказки управляющему — не чаще.
const NOTICE_EVERY: Duration = Duration::from_secs(1);
/// Сколько показывать уведомление в интерфейсе.
pub const NOTICE_SHOW: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq)]
pub enum RcInbound {
    Rc(RcMsg),
    Ptr(PtrMsg),
    In(InMsg),
    Draw(DrawMsg),
}

/// Действие зрителя в режиме рисования (из интерфейса); координаты — доли картинки.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DrawAct {
    Mode(bool),
    /// 📌 «Не исчезать» — для следующих линий.
    Keep(bool),
    Down { x: f32, y: f32 },
    Move { x: f32, y: f32 },
    Up,
    Clear,
}

/// Наша незаконченная линия.
struct OpenLine {
    id: u32,
    /// Точек в линии вместе с неотправленными.
    len: usize,
    last: Pt,
    pending: Vec<Pt>,
}

/// Режим рисования (только на одной трансляции).
struct Drawing {
    streamer: String,
    me: String,
    session: Session,
    keep: bool,
    open: Option<OpenLine>,
    /// Когда отправили последнюю пачку точек / любое сообщение рисования.
    flushed: Instant,
    spoke: Instant,
}

type SurfaceFactory = Box<dyn Fn() -> Option<Box<dyn DrawSurface>> + Send>;

/// Хуки ввода (у стримера — пауза «друг главнее» и Ctrl+Alt+Пробел, у управляющего — перехват клавиш).
trait InputHooks: Send {
    fn set_host_watch(&self, on: bool);
    fn set_guest_capture(&self, on: bool, ptt_vk: u32);
}

impl InputHooks for Hooks {
    fn set_host_watch(&self, on: bool) {
        Hooks::set_host_watch(self, on);
    }
    fn set_guest_capture(&self, on: bool, ptt_vk: u32) {
        Hooks::set_guest_capture(self, on, ptt_vk);
    }
}

/// Запуск хуков; `None` — не встали.
type HooksFactory = Box<dyn Fn(UnboundedSender<HookEvent>) -> Option<Box<dyn InputHooks>> + Send>;

/// Тесты: хуки «встали», но ничего не делают.
#[cfg(test)]
struct NoopHooks;

#[cfg(test)]
impl InputHooks for NoopHooks {
    fn set_host_watch(&self, _: bool) {}
    fn set_guest_capture(&self, _: bool, _: u32) {}
}

/// Хуки не встали — управление (уровень Control) не выдаётся.
const NO_HOOKS: &str = "Перехват ввода недоступен — управление не выдано";

pub fn is_rc_topic(topic: Option<&str>) -> bool {
    matches!(topic, Some(proto::TOPIC_RC | proto::TOPIC_PTR | proto::TOPIC_IN | proto::TOPIC_DRAW))
}

pub fn parse_inbound(topic: Option<&str>, payload: &[u8]) -> Option<RcInbound> {
    match topic? {
        proto::TOPIC_RC => proto::decode_rc(payload).map(RcInbound::Rc),
        proto::TOPIC_PTR => proto::decode_ptr(payload).map(RcInbound::Ptr),
        proto::TOPIC_IN => proto::decode_in(payload).map(RcInbound::In),
        proto::TOPIC_DRAW => proto::decode_draw(payload).map(RcInbound::Draw),
        _ => None,
    }
}

/// Сообщение в комнату. `to` пуст — всем.
#[derive(Debug, Clone)]
pub struct Outgoing {
    pub topic: &'static str,
    pub payload: Vec<u8>,
    pub reliable: bool,
    pub to: Vec<String>,
}

fn rc_to(to: &str, msg: &RcMsg) -> Outgoing {
    Outgoing { topic: proto::TOPIC_RC, payload: proto::encode(msg), reliable: true, to: vec![to.to_string()] }
}

/// Для интерфейса стримера.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RcHostView {
    /// Запросы: (identity, уровень).
    pub pending: Vec<(String, Level)>,
    /// Кто управляет (identity).
    pub controller: Option<String>,
    /// У кого указка (identity), включая управляющего.
    pub pointers: Vec<String>,
    pub paused: bool,
    /// Последняя причина, почему ввод не выполнен.
    pub blocked: Option<String>,
    /// Окно указки недоступно (старая Windows).
    pub no_overlay: bool,
    /// На экране есть рисунки зрителей.
    pub drawings: bool,
}

/// Для интерфейса зрителя (на одного стримера).
#[derive(Debug, Clone, PartialEq)]
pub struct RcGuestView {
    pub phase: GuestPhase,
    pub layout: String,
    pub paused: bool,
    pub upgrade_pending: bool,
    /// Стример умеет показывать рисование.
    pub draw_ok: bool,
    /// Мы сейчас рисуем на этой трансляции; `keep` — 📌 включена.
    pub drawing: bool,
    pub keep: bool,
}

/// Чужая указка поверх трансляции.
#[derive(Debug, Clone, PartialEq)]
pub struct RcPointerView {
    pub who: String,
    pub x: f32,
    pub y: f32,
    pub controlling: bool,
}

pub struct RcEngine {
    host: HostAccess,
    guests: HashMap<String, GuestAccess>,
    host_held: Held,
    /// Что мы зажали у стримера, которым управляем.
    guest_held: Held,
    injector: Box<dyn Injector>,
    hooks: Option<Box<dyn InputHooks>>,
    /// Хуки не встали — до следующей нужды в них не повторяем (повтор — только при выдаче управления).
    hooks_failed: bool,
    start_hooks: HooksFactory,
    hook_tx: UnboundedSender<HookEvent>,
    overlay: Option<Overlay>,
    overlay_failed: bool,
    target: Option<Target>,
    /// Указки зрителей на нашей трансляции: identity → (x, y).
    host_ptrs: HashMap<String, (f32, f32)>,
    /// Чьи трансляции смотрим (как `watching` голоса: обрыв связи список не меняет).
    watched: HashSet<String>,
    /// Последний `State` от стримеров, которых смотрим (кого из зрителей рисовать).
    seen_states: HashMap<String, Vec<StateEntry>>,
    /// Указки у чужих трансляций: стример → (кто → x, y).
    seen_ptrs: HashMap<String, HashMap<String, (f32, f32)>>,
    seq: u64,
    /// Последняя указка управляющего у нас (стример): двигаем курсор только при изменении — «пульс» раз в 1 с не отбирает мышь.
    ctl_ptr_last: Option<(f32, f32)>,
    /// Последняя отправленная указка: (когда, стример, x, y).
    ptr_last: Option<(Instant, String, f32, f32)>,
    focus: bool,
    ptt_vk: u32,
    state_sent: Option<Instant>,
    notice_sent: Option<Instant>,
    blocked: Option<String>,
    /// Последнее уведомление для интерфейса.
    pub notice: Option<(String, Instant)>,
    names: HashMap<String, String>,
    /// Наш режим рисования.
    drawing: Option<Drawing>,
    next_line: u32,
    /// Рисунки на чужих трансляциях (и наши): стример → доска.
    boards: HashMap<String, Board>,
    /// Рисунки зрителей на нашей трансляции.
    host_board: Board,
    /// Слой с рисунками на нашем экране: есть, пока у кого-то доступ.
    surface: Option<Box<dyn DrawSurface>>,
    make_surface: SurfaceFactory,
    /// Без хуков и окон (тесты); сдвиг времени — для них же.
    #[cfg(test)]
    headless: bool,
    #[cfg(test)]
    skew: Duration,
}

impl RcEngine {
    pub fn new(hook_tx: UnboundedSender<HookEvent>) -> Self {
        Self::with_surface(hook_tx, Box::new(|| DrawOverlay::new().map(|o| Box::new(o) as Box<dyn DrawSurface>)))
    }

    /// Для тестов: без хуков и окон, время двигает `skip`.
    #[cfg(test)]
    fn headless(injector: Box<dyn Injector>, make_surface: SurfaceFactory) -> Self {
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        Self { injector, headless: true, start_hooks: Box::new(|_| Some(Box::new(NoopHooks))), ..Self::with_surface(tx, make_surface) }
    }

    #[cfg(test)]
    fn skip(&mut self, ms: u64) {
        self.skew += Duration::from_millis(ms);
    }

    #[cfg(test)]
    fn now(&self) -> Instant {
        Instant::now() + self.skew
    }

    #[cfg(not(test))]
    fn now(&self) -> Instant {
        Instant::now()
    }

    #[cfg(test)]
    fn windows_allowed(&self) -> bool {
        !self.headless
    }

    #[cfg(not(test))]
    fn windows_allowed(&self) -> bool {
        true
    }

    fn with_surface(hook_tx: UnboundedSender<HookEvent>, make_surface: SurfaceFactory) -> Self {
        Self {
            host: HostAccess::default(),
            guests: HashMap::new(),
            host_held: Held::default(),
            guest_held: Held::default(),
            injector: inject::injector(),
            hooks: None,
            hooks_failed: false,
            start_hooks: Box::new(|tx| Hooks::start(tx).map(|h| Box::new(h) as Box<dyn InputHooks>)),
            hook_tx,
            overlay: None,
            overlay_failed: false,
            target: None,
            host_ptrs: HashMap::new(),
            watched: HashSet::new(),
            seen_states: HashMap::new(),
            seen_ptrs: HashMap::new(),
            seq: 0,
            ctl_ptr_last: None,
            ptr_last: None,
            focus: true,
            ptt_vk: 0,
            state_sent: None,
            notice_sent: None,
            blocked: None,
            notice: None,
            names: HashMap::new(),
            drawing: None,
            next_line: 0,
            boards: HashMap::new(),
            host_board: Board::default(),
            surface: None,
            make_surface,
            #[cfg(test)]
            headless: false,
            #[cfg(test)]
            skew: Duration::ZERO,
        }
    }

    pub fn set_names(&mut self, names: &HashMap<String, String>) {
        if &self.names != names {
            self.names = names.clone();
            self.sync_overlay();
            self.sync_surface();
        }
    }

    pub fn set_ptt_key(&mut self, vk: u32) {
        self.ptt_vk = vk;
        self.sync_hooks();
    }

    fn name(&self, id: &str) -> String {
        self.names.get(id).cloned().unwrap_or_else(|| id.to_string())
    }

    fn note(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), Instant::now()));
    }

    // ------------------------------------------------------------ стример

    /// Что сейчас транслируем. Смена/конец трансляции — весь доступ сброшен.
    pub fn set_target(&mut self, t: Option<Target>, viewers: &HashSet<String>) -> Vec<Outgoing> {
        if self.target == t {
            return Vec::new();
        }
        let had = self.target.is_some();
        self.target = t;
        if had { self.stream_stopped(viewers) } else { Vec::new() }
    }

    pub fn stream_stopped(&mut self, viewers: &HashSet<String>) -> Vec<Outgoing> {
        let outs = self.host.on_stream_stopped();
        self.run_host(outs, viewers)
    }

    pub fn revoke_all(&mut self, viewers: &HashSet<String>) -> Vec<Outgoing> {
        let outs = self.host.revoke_all();
        self.run_host(outs, viewers)
    }

    pub fn respond(&mut self, who: &str, grant: Option<Level>, viewers: &HashSet<String>) -> Vec<Outgoing> {
        let now = self.now();
        // без хуков нет паузы «друг главнее» и Ctrl+Alt+Пробел: управление не выдаём (указке они не нужны)
        if grant.is_some_and(|l| l >= Level::Control) && !self.ensure_hooks() {
            log::warn!("управление: хуки ввода не встали — запрос {who} отклонён");
            self.note(NO_HOOKS);
            let outs = self.host.respond(who, None, Session::random(), now);
            return self.run_host(outs, viewers);
        }
        if grant.is_some() {
            // слой — до ответа: в Grant сказано, можно ли рисовать
            if self.surface.is_none() {
                self.surface = (self.make_surface)();
            }
            self.host.set_draw(self.surface.is_some());
            // новая сессия: незаконченная линия старой больше не продолжится
            self.host_board.end_open(who, now);
        }
        let outs = self.host.respond(who, grant, Session::random(), now);
        self.run_host(outs, viewers)
    }

    fn state_msg(&self, now: Instant) -> RcMsg {
        RcMsg::State { entries: self.host.state(now), layout: inject::foreground_layout(), draw: self.host.draw() }
    }

    fn state_targets(&self, viewers: &HashSet<String>) -> Vec<String> {
        let mut to: HashSet<String> = viewers.clone();
        for e in self.host.state(self.now()) {
            to.insert(e.who);
        }
        to.into_iter().collect()
    }

    fn run_host(&mut self, outs: Vec<HostOut>, viewers: &HashSet<String>) -> Vec<Outgoing> {
        let mut res = Vec::new();
        let now = self.now();
        for o in outs {
            match o {
                HostOut::Send { to, msg } => res.push(rc_to(&to, &msg)),
                HostOut::BroadcastState => {
                    let to = self.state_targets(viewers);
                    if !to.is_empty() {
                        res.push(Outgoing { topic: proto::TOPIC_RC, payload: proto::encode(&self.state_msg(now)), reliable: true, to });
                    }
                    self.state_sent = Some(now);
                }
                HostOut::ReleaseAll => {
                    for ev in self.host_held.release_all() {
                        self.raw_inject(&ev);
                    }
                }
                HostOut::Ask { who, .. } => {
                    let n = self.name(&who);
                    log::info!("управление: запрос от {n}");
                }
                HostOut::Cancelled { .. } => {}
            }
        }
        self.host_ptrs.retain(|w, _| self.host.has_grant(w));
        if self.host.controller().is_none() {
            self.ctl_ptr_last = None;
        }
        let host = &self.host;
        self.host_board.retain(|w| host.has_grant(w));
        self.sync_hooks();
        self.sync_overlay();
        self.sync_surface();
        res
    }

    /// Ввод без проверок (только «отпустить»).
    fn raw_inject(&mut self, ev: &InputEv) {
        match *ev {
            InputEv::Button { b, down, .. } => self.injector.button(b, down),
            InputEv::Key { sc, ext, down } => self.injector.key(sc, ext, down),
            InputEv::Wheel { .. } => {}
        }
    }

    fn move_to(&mut self, x: f32, y: f32) -> Result<(i32, i32), Blocked> {
        let t = self.target.ok_or(Blocked::Outside)?;
        // свёрнутое окно (или за пределами экрана) — курсор не трогаем, иначе его утащит в угол
        let rect = inject::visible_rect(&t).ok_or(Blocked::Outside)?;
        let p = from_norm(rect, x, y);
        self.injector.mouse_to(to_absolute(p.0, p.1, inject::virtual_desk()));
        Ok(p)
    }

    fn inject(&mut self, ev: &InputEv) -> Result<(), Blocked> {
        let t = self.target.ok_or(Blocked::Outside)?;
        match *ev {
            InputEv::Button { b, down: true, x, y } => {
                let rect = inject::visible_rect(&t).ok_or(Blocked::Outside)?;
                let p = from_norm(rect, x, y);
                inject::check_point(&t, p.0, p.1)?;
                self.move_to(x, y)?;
                self.injector.button(b, true);
            }
            InputEv::Button { b, down: false, .. } => self.injector.button(b, false),
            InputEv::Wheel { dx, dy, x, y } => {
                let rect = inject::visible_rect(&t).ok_or(Blocked::Outside)?;
                let p = from_norm(rect, x, y);
                inject::check_point(&t, p.0, p.1)?;
                self.move_to(x, y)?;
                self.injector.wheel(dx, dy);
            }
            InputEv::Key { sc, ext, down: true } => {
                if super::keys::host_forbidden_key(sc, ext) {
                    return Ok(());
                }
                inject::check_keys(&t)?;
                self.injector.key(sc, ext, true);
            }
            InputEv::Key { sc, ext, down: false } => self.injector.key(sc, ext, false),
        }
        self.host_held.apply(ev);
        Ok(())
    }

    fn blocked_notice(&mut self, who: &str, b: Blocked) -> Vec<Outgoing> {
        self.blocked = Some(b.text().to_string());
        let now = self.now();
        if self.notice_sent.is_some_and(|t| now.duration_since(t) < NOTICE_EVERY) {
            return Vec::new();
        }
        self.notice_sent = Some(now);
        log::info!("управление: ввод от {who} не выполнен: {b:?}");
        vec![rc_to(who, &RcMsg::Notice { text: b.text().to_string() })]
    }

    // ------------------------------------------------------------ входящие

    pub fn inbound(&mut self, from: &str, me: &str, msg: RcInbound, viewers: &HashSet<String>) -> Vec<Outgoing> {
        let now = self.now();
        match msg {
            RcInbound::Draw(m) => {
                self.inbound_draw(from, me, &m, now);
                Vec::new()
            }
            RcInbound::Rc(m @ (RcMsg::Request { .. } | RcMsg::Take { .. })) => {
                if self.target.is_none() {
                    // не транслируем — сразу отказ
                    return if matches!(m, RcMsg::Request { .. }) { vec![rc_to(from, &RcMsg::Deny)] } else { Vec::new() };
                }
                let outs = self.host.on_rc(from, &m, now);
                self.run_host(outs, viewers)
            }
            RcInbound::Rc(RcMsg::Notice { text }) => {
                if self.guests.get(from).is_some_and(|g| g.controlling()) {
                    self.note(text);
                }
                Vec::new()
            }
            RcInbound::Rc(m) => {
                if let RcMsg::State { entries, .. } = &m
                    && self.watched.contains(from)
                {
                    self.seen_states.insert(from.to_string(), entries.clone());
                    let ids: HashSet<&str> = entries.iter().map(|e| e.who.as_str()).collect();
                    if let Some(p) = self.seen_ptrs.get_mut(from) {
                        p.retain(|w, _| ids.contains(w.as_str()));
                    }
                    if let Some(b) = self.boards.get_mut(from) {
                        b.retain(|w| ids.contains(w));
                    }
                }
                if matches!(m, RcMsg::Revoke)
                    && let Some(b) = self.boards.get_mut(from)
                {
                    b.clear_user(me);
                }
                let g = self.guests.entry(from.to_string()).or_default();
                let was = g.controlling();
                let text = g.on_rc(&m, me);
                let take = g.pending_take();
                let now_ctl = g.controlling();
                if let Some(t) = text {
                    self.note(t);
                }
                let mut out = Vec::new();
                if let Some(t) = take {
                    out.push(rc_to(from, &t));
                }
                if was && !now_ctl {
                    self.guest_held.release_all();
                }
                out.extend(self.sync_drawing());
                self.sync_hooks();
                out
            }
            RcInbound::Ptr(p) => {
                if self.host.accept_ptr(from, &p.s, now) {
                    self.host_ptrs.insert(from.to_string(), (p.x, p.y));
                    if self.host.controller() == Some(from)
                        && !self.host.paused(now)
                        && self.ctl_ptr_last != Some((p.x, p.y))
                    {
                        self.ctl_ptr_last = Some((p.x, p.y));
                        let _ = self.move_to(p.x, p.y);
                    }
                    self.sync_overlay();
                    return Vec::new();
                }
                // чужая указка на чужой трансляции: рисуем, если её стример выдал доступ этому зрителю
                if let Some(streamer) =
                    self.seen_states.iter().find(|(_, e)| e.iter().any(|e| e.who == from)).map(|(s, _)| s.clone())
                {
                    self.seen_ptrs.entry(streamer).or_default().insert(from.to_string(), (p.x, p.y));
                }
                Vec::new()
            }
            RcInbound::In(m) => match self.host.accept_input(from, &m, now) {
                // управление выдаётся только с хуками; пропали — ввод не выполняем
                Verdict::Inject if self.hooks.is_none() => {
                    log::warn!("управление: ввод от {from} отброшен — хуков нет");
                    Vec::new()
                }
                Verdict::Inject => match self.inject(&m.ev) {
                    Ok(()) => {
                        self.blocked = None;
                        Vec::new()
                    }
                    Err(b) => self.blocked_notice(from, b),
                },
                Verdict::Drop(why) => {
                    log::debug!("управление: ввод от {from} отброшен: {why}");
                    Vec::new()
                }
            },
        }
    }

    pub fn left(&mut self, who: &str, viewers: &HashSet<String>) -> Vec<Outgoing> {
        self.guests.remove(who);
        self.seen_states.remove(who);
        self.seen_ptrs.remove(who);
        for p in self.seen_ptrs.values_mut() {
            p.remove(who);
        }
        self.boards.remove(who);
        for b in self.boards.values_mut() {
            b.clear_user(who);
        }
        self.sync_drawing();
        let outs = self.host.on_left(who);
        let r = self.run_host(outs, viewers);
        self.sync_hooks();
        r
    }

    /// Выход из комнаты: всё забыть (сообщения уже не отправить).
    pub fn leave_room(&mut self) {
        let outs = self.host.revoke_all();
        let _ = self.run_host(outs, &HashSet::new());
        self.guests.clear();
        self.guest_held.release_all();
        self.seen_states.clear();
        self.seen_ptrs.clear();
        self.boards.clear();
        self.drawing = None;
        self.ptr_last = None;
        self.sync_hooks();
    }

    // ------------------------------------------------------------ зритель

    pub fn request(&mut self, streamer: &str, level: Level) -> Vec<Outgoing> {
        let m = self.guests.entry(streamer.to_string()).or_default().request(level, Instant::now());
        m.map(|m| vec![rc_to(streamer, &m)]).unwrap_or_default()
    }

    pub fn take(&mut self, streamer: &str, on: bool) -> Vec<Outgoing> {
        let mut out = if on { self.stop_drawing() } else { Vec::new() };
        // управлять можно только одним: взяли другого — прежнему «вернуть указку»
        if on && let Some(other) = self.controlled().filter(|o| o != streamer) {
            out.extend(self.take(&other, false));
        }
        let Some(g) = self.guests.get_mut(streamer) else { return out };
        let m = g.take(on, Instant::now());
        if !on {
            out.extend(self.release_guest(streamer));
        }
        if let Some(m) = m {
            out.push(rc_to(streamer, &m));
        }
        self.sync_hooks();
        out
    }

    /// Отпустить у стримера всё, что мы зажали (потеря фокуса, возврат к указке).
    fn release_guest(&mut self, streamer: &str) -> Vec<Outgoing> {
        let evs = self.guest_held.release_all();
        let Some(s) = self.guests.get(streamer).and_then(|g| g.session().cloned()) else { return Vec::new() };
        evs.into_iter().map(|ev| self.in_msg(streamer, &s, ev)).collect()
    }

    fn in_msg(&mut self, streamer: &str, s: &Session, ev: InputEv) -> Outgoing {
        self.seq += 1;
        Outgoing {
            topic: proto::TOPIC_IN,
            payload: proto::encode(&InMsg { s: s.clone(), seq: self.seq, ev }),
            reliable: true,
            to: vec![streamer.to_string()],
        }
    }

    pub fn pointer(&mut self, streamer: &str, x: f32, y: f32) -> Vec<Outgoing> {
        // рисуем и управляем: курсор друга стоит на месте
        if self.drawing.is_some() && self.guests.get(streamer).is_some_and(|g| g.controlling()) {
            return Vec::new();
        }
        let Some(s) = self.guests.get(streamer).and_then(|g| g.session().cloned()) else { return Vec::new() };
        let now = self.now();
        if let Some((at, st, px, py)) = &self.ptr_last
            && st == streamer
            && (now.duration_since(*at) < PTR_EVERY || (*px == x && *py == y))
        {
            return Vec::new();
        }
        self.ptr_last = Some((now, streamer.to_string(), x, y));
        // всем в комнате: стример двигает указку/курсор, остальные зрители рисуют её поверх трансляции
        vec![Outgoing { topic: proto::TOPIC_PTR, payload: proto::encode(&PtrMsg { s, x, y }), reliable: false, to: Vec::new() }]
    }

    pub fn input(&mut self, streamer: &str, ev: InputEv) -> Vec<Outgoing> {
        if self.drawing.is_some() {
            return Vec::new();
        }
        // отпускание кнопки, которую у друга не нажимали (ею вышли из рисования), стало бы там щелчком
        if let InputEv::Button { b, down: false, .. } = ev
            && !self.guest_held.has_button(b)
        {
            return Vec::new();
        }
        let Some(g) = self.guests.get(streamer) else { return Vec::new() };
        if !g.controlling() {
            return Vec::new();
        }
        let Some(s) = g.session().cloned() else { return Vec::new() };
        self.guest_held.apply(&ev);
        vec![self.in_msg(streamer, &s, ev)]
    }

    /// Перестали смотреть трансляцию — управление ею выключить.
    pub fn stop_watching(&mut self, streamer: &str) -> Vec<Outgoing> {
        let mut out = if self.drawing.as_ref().is_some_and(|d| d.streamer == streamer) { self.stop_drawing() } else { Vec::new() };
        if self.guests.get(streamer).is_some_and(|g| g.controlling()) {
            out.extend(self.take(streamer, false));
        }
        // вернёмся — начнём с чистого листа: пока не смотрим, чужие указки и линии не копим
        self.watched.remove(streamer);
        self.forget_stream(streamer);
        out
    }

    pub fn start_watching(&mut self, streamer: &str) {
        if self.watched.insert(streamer.to_string()) {
            self.forget_stream(streamer);
        }
    }

    /// Вышли из канала: ничего не смотрим.
    pub fn forget_watching(&mut self) {
        for st in std::mem::take(&mut self.watched) {
            self.forget_stream(&st);
        }
    }

    fn forget_stream(&mut self, streamer: &str) {
        self.boards.remove(streamer);
        self.seen_states.remove(streamer);
        self.seen_ptrs.remove(streamer);
    }

    // ------------------------------------------------------------ рисование

    pub fn draw(&mut self, streamer: &str, me: &str, act: DrawAct) -> Vec<Outgoing> {
        let now = self.now();
        if act == DrawAct::Mode(true) {
            return self.start_drawing(streamer, me, now);
        }
        let Some(d) = self.drawing.as_mut().filter(|d| d.streamer == streamer) else { return Vec::new() };
        match act {
            DrawAct::Mode(_) => self.stop_drawing(),
            DrawAct::Keep(on) => {
                d.keep = on;
                Vec::new()
            }
            DrawAct::Down { x, y } => {
                let mut out = self.end_line(now);
                out.extend(self.start_line(proto::quant(x, y), now));
                out
            }
            DrawAct::Move { x, y } => {
                let p = proto::quant(x, y);
                let near = |l: Pt| l.0.abs_diff(p.0) < MIN_STEP && l.1.abs_diff(p.1) < MIN_STEP;
                if d.open.as_ref().is_none_or(|l| near(l.last)) { Vec::new() } else { self.add_point(p, now) }
            }
            DrawAct::Up => self.end_line(now),
            DrawAct::Clear => {
                d.open = None;
                self.send_draw(DrawOp::Clear, now)
            }
        }
    }

    fn start_drawing(&mut self, streamer: &str, me: &str, now: Instant) -> Vec<Outgoing> {
        let Some(session) = self.guests.get(streamer).filter(|g| g.draw()).and_then(|g| g.session().cloned()) else {
            return Vec::new();
        };
        if self.drawing.as_ref().is_some_and(|d| d.streamer == streamer) {
            return Vec::new();
        }
        let mut out = self.stop_drawing();
        match self.controlled() {
            Some(st) if st == streamer => out.extend(self.release_guest(&st)),
            // управляли другим: ему во время рисования нечем было бы подтверждать связь
            Some(st) => out.extend(self.take(&st, false)),
            None => {}
        }
        self.drawing = Some(Drawing {
            streamer: streamer.to_string(),
            me: me.to_string(),
            session,
            keep: false,
            open: None,
            flushed: now,
            spoke: now,
        });
        self.sync_hooks();
        out
    }

    fn stop_drawing(&mut self) -> Vec<Outgoing> {
        if self.drawing.is_none() {
            return Vec::new();
        }
        let out = self.end_line(self.now());
        self.drawing = None;
        self.sync_hooks();
        out
    }

    /// После сообщений стримера: доступа нет — режим выключен; новая сессия — линия закончена.
    fn sync_drawing(&mut self) -> Vec<Outgoing> {
        let Some(d) = &mut self.drawing else { return Vec::new() };
        let g = self.guests.get(&d.streamer).filter(|g| g.draw());
        let Some(session) = g.and_then(|g| g.session().cloned()) else {
            let (st, me) = (d.streamer.clone(), d.me.clone());
            self.drawing = None;
            let now = self.now();
            if let Some(b) = self.boards.get_mut(&st) {
                b.end_open(&me, now);
            }
            self.sync_hooks();
            return Vec::new();
        };
        if d.session == session {
            return Vec::new();
        }
        d.session = session;
        self.end_line(self.now())
    }

    /// Отправить и сразу показать у себя (точки своей линии уже показаны — `add_point`).
    fn send_draw(&mut self, op: DrawOp, now: Instant) -> Vec<Outgoing> {
        let Some(d) = &mut self.drawing else { return Vec::new() };
        d.spoke = now;
        if !matches!(op, DrawOp::Points { .. } | DrawOp::Ping) {
            self.boards.entry(d.streamer.clone()).or_default().apply(&d.me, &op, now);
        }
        // линии видят все зрители, «я на связи» нужно только стримеру
        let to = if op == DrawOp::Ping { vec![d.streamer.clone()] } else { Vec::new() };
        let m = DrawMsg { to: d.streamer.clone(), s: Some(d.session.clone()), op };
        vec![Outgoing { topic: proto::TOPIC_DRAW, payload: proto::encode(&m), reliable: true, to }]
    }

    fn start_line(&mut self, p: Pt, now: Instant) -> Vec<Outgoing> {
        let Some(d) = &mut self.drawing else { return Vec::new() };
        self.next_line = self.next_line.wrapping_add(1);
        let id = self.next_line;
        d.open = Some(OpenLine { id, len: 1, last: p, pending: Vec::new() });
        d.flushed = now;
        let keep = d.keep;
        self.send_draw(DrawOp::Start { id, keep, p }, now)
    }

    fn add_point(&mut self, p: Pt, now: Instant) -> Vec<Outgoing> {
        let mut out = Vec::new();
        // предел точек: продолжаем новой линией с того же места
        if let Some(last) = self.drawing.as_ref().and_then(|d| d.open.as_ref()).filter(|l| l.len >= MAX_POINTS).map(|l| l.last) {
            out.extend(self.end_line(now));
            out.extend(self.start_line(last, now));
        }
        let Some(d) = &mut self.drawing else { return out };
        let Some(l) = &mut d.open else { return out };
        // очень частая мышь: одной пачки хватает, иначе упрёмся в лимит сообщений у получателей
        if l.pending.len() >= MAX_BATCH && now.saturating_duration_since(d.flushed) < DRAW_EVERY {
            return out;
        }
        l.len += 1;
        l.last = p;
        l.pending.push(p);
        if let Some(b) = self.boards.get_mut(&d.streamer) {
            b.push_point(&d.me, l.id, p, now);
        }
        if now.saturating_duration_since(d.flushed) >= DRAW_EVERY {
            out.extend(self.flush_line(now));
        }
        out
    }

    fn flush_line(&mut self, now: Instant) -> Vec<Outgoing> {
        let Some(d) = &mut self.drawing else { return Vec::new() };
        let Some(l) = d.open.as_mut().filter(|l| !l.pending.is_empty()) else { return Vec::new() };
        let (id, pts) = (l.id, std::mem::take(&mut l.pending));
        d.flushed = now;
        pts.chunks(MAX_BATCH).flat_map(|c| self.send_draw(DrawOp::Points { id, p: c.to_vec() }, now)).collect()
    }

    fn end_line(&mut self, now: Instant) -> Vec<Outgoing> {
        let mut out = self.flush_line(now);
        if let Some(l) = self.drawing.as_mut().and_then(|d| d.open.take()) {
            out.extend(self.send_draw(DrawOp::End { id: l.id }, now));
        }
        out
    }

    fn tick_drawing(&mut self, now: Instant) -> Vec<Outgoing> {
        for b in self.boards.values_mut() {
            b.tick(now);
        }
        if self.host_board.tick(now) {
            self.sync_surface();
        }
        let Some(d) = &self.drawing else { return Vec::new() };
        if now.saturating_duration_since(d.flushed) >= DRAW_EVERY {
            let out = self.flush_line(now);
            if !out.is_empty() {
                return out;
            }
        }
        match &self.drawing {
            Some(d) if now.saturating_duration_since(d.spoke) >= HEARTBEAT => match d.open.as_ref().map(|l| l.last) {
                // кнопка нажата, мышь стоит: повтор точки, чтобы линию не сочли брошенной
                Some(last) => self.add_point(last, now),
                None => self.send_draw(DrawOp::Ping, now),
            },
            _ => Vec::new(),
        }
    }

    fn inbound_draw(&mut self, from: &str, me: &str, m: &DrawMsg, now: Instant) {
        if from == me {
            return;
        }
        if m.to == me {
            let allowed = m.op != DrawOp::HostClear
                && self.target.is_some()
                && self.surface.is_some()
                && m.s.as_ref().is_some_and(|s| self.host.accept_ptr(from, s, now));
            if allowed && self.host_board.apply(from, &m.op, now) {
                self.sync_surface();
            }
            return;
        }
        if m.op == DrawOp::HostClear {
            if from == m.to {
                if let Some(b) = self.boards.get_mut(from) {
                    b.clear();
                }
                // нашу линию тоже стёрли — не продолжаем
                if let Some(d) = self.drawing.as_mut().filter(|d| d.streamer == from) {
                    d.open = None;
                }
            }
            return;
        }
        // отправителя подставляет SFU, а кому можно рисовать — говорит только сам стример
        if self.seen_states.get(&m.to).is_some_and(|e| e.iter().any(|e| e.who == from)) {
            self.boards.entry(m.to.clone()).or_default().apply(from, &m.op, now);
        }
    }

    /// Трансляция останавливается (или перезапускается с другим качеством): рисунки стереть сразу, не дожидаясь
    /// снятия дорожек. Перезапуск с тем же источником `set_target` не замечает; доступ остаётся на его усмотрение.
    pub fn stream_stopping(&mut self, me: &str) -> Vec<Outgoing> {
        if self.host.is_active() { self.host_clear_drawings(me) } else { Vec::new() }
    }

    /// Стример: стереть все рисунки у себя и у зрителей.
    pub fn host_clear_drawings(&mut self, me: &str) -> Vec<Outgoing> {
        self.host_board.clear();
        self.sync_surface();
        let m = DrawMsg { to: me.to_string(), s: None, op: DrawOp::HostClear };
        vec![Outgoing { topic: proto::TOPIC_DRAW, payload: proto::encode(&m), reliable: true, to: Vec::new() }]
    }

    fn sync_surface(&mut self) {
        if !self.host.is_active() {
            if let Some(s) = self.surface.take() {
                s.show(None, DrawView::default(), HashMap::new());
            }
            self.host.set_draw(false);
            return;
        }
        let Some(s) = &self.surface else { return };
        let view = self.host_board.view();
        let colors = view
            .strokes
            .iter()
            .map(|(who, _)| {
                let c = crate::remote_ui::pointer_color(&self.name(who));
                (who.clone(), [c.r(), c.g(), c.b()])
            })
            .collect();
        s.show(self.target, view, colors);
    }

    /// Рисунки на трансляциях, которые мы смотрим: стример → линии.
    pub fn draw_views(&self) -> HashMap<String, DrawView> {
        self.boards.iter().filter(|(_, b)| !b.is_empty()).map(|(s, b)| (s.clone(), b.view())).collect()
    }

    fn controlled(&self) -> Option<String> {
        self.guests.iter().find(|(_, g)| g.controlling()).map(|(s, _)| s.clone())
    }

    pub fn set_focus(&mut self, focus: bool) -> Vec<Outgoing> {
        self.focus = focus;
        // без фокуса линия закончена, режим остаётся
        let mut out = if focus { Vec::new() } else { self.end_line(self.now()) };
        if !focus && let Some(st) = self.controlled() {
            out.extend(self.release_guest(&st));
        }
        self.sync_hooks();
        out
    }

    pub fn hook(&mut self, ev: HookEvent, viewers: &HashSet<String>) -> Vec<Outgoing> {
        match ev {
            HookEvent::RealInput => {
                let outs = self.host.on_real_input(self.now());
                self.run_host(outs, viewers)
            }
            HookEvent::Panic => {
                log::info!("управление: Ctrl+Alt+Пробел — доступ забран");
                self.revoke_all(viewers)
            }
            HookEvent::GuestKey { sc, ext, down, .. } => match self.controlled() {
                Some(st) => self.input(&st, InputEv::Key { sc, ext, down }),
                None => Vec::new(),
            },
            // рисуем: правый Ctrl ничего не переключает
            HookEvent::GuestReturn if self.drawing.is_some() => Vec::new(),
            HookEvent::GuestReturn => match self.controlled() {
                Some(st) => self.take(&st, false),
                None => Vec::new(),
            },
        }
    }

    pub fn tick(&mut self, viewers: &HashSet<String>) -> Vec<Outgoing> {
        let now = self.now();
        let outs = self.host.tick(now);
        let mut out = if outs.is_empty() { Vec::new() } else { self.run_host(outs, viewers) };
        if self.host.is_active() && self.state_sent.is_none_or(|t| now.duration_since(t) >= STATE_RESEND) {
            out.extend(self.run_host(vec![HostOut::BroadcastState], viewers));
        }
        let mut notes = Vec::new();
        for g in self.guests.values_mut() {
            if let Some(t) = g.tick(now) {
                notes.push(t);
            }
        }
        for t in notes {
            self.note(t);
        }
        out.extend(self.tick_drawing(now));
        // управляем, но стоим на месте — напомнить о себе, иначе у стримера пауза по тишине.
        // В рисовании — нет (там Ping): повтор указки, которую друг пропустил, сдвинул бы его курсор.
        if self.drawing.is_none()
            && let Some(st) = self.controlled()
            && let Some((at, s, x, y)) = self.ptr_last.clone()
            && s == st
            && now.duration_since(at) >= HEARTBEAT
            && let Some(sess) = self.guests.get(&st).and_then(|g| g.session().cloned())
        {
            self.ptr_last = Some((now, s, x, y));
            out.push(Outgoing {
                topic: proto::TOPIC_PTR,
                payload: proto::encode(&PtrMsg { s: sess, x, y }),
                reliable: false,
                to: Vec::new(),
            });
        }
        if self.notice.as_ref().is_some_and(|(_, at)| now.duration_since(*at) > NOTICE_SHOW) {
            self.notice = None;
        }
        out
    }

    // ------------------------------------------------------------ хуки и окно указки

    /// Клавиши уходят другу: управляем, окно Murmur в фокусе и не рисуем.
    fn guest_capture(&self) -> bool {
        self.focus && self.drawing.is_none() && self.controlled().is_some()
    }

    /// Хуки стоят (запускает, если ещё нет — и после прошлой неудачи).
    fn ensure_hooks(&mut self) -> bool {
        if self.hooks.is_none() {
            self.hooks = (self.start_hooks)(self.hook_tx.clone());
            self.hooks_failed = self.hooks.is_none();
        }
        self.hooks.is_some()
    }

    fn sync_hooks(&mut self) {
        let host = self.host.is_active();
        let guest = self.guest_capture();
        if !host && !guest {
            self.hooks = None;
            self.hooks_failed = false;
            return;
        }
        if self.hooks.is_none() && !self.hooks_failed && !self.ensure_hooks() {
            self.note("Перехват ввода недоступен");
        }
        let Some(h) = &self.hooks else { return };
        h.set_host_watch(host);
        h.set_guest_capture(guest, self.ptt_vk);
    }

    fn sync_overlay(&mut self) {
        if !self.host.is_active() {
            self.overlay = None;
            self.host_ptrs.clear();
            return;
        }
        if !self.windows_allowed() {
            return;
        }
        if self.overlay.is_none() && !self.overlay_failed {
            self.overlay = Overlay::new();
            self.overlay_failed = self.overlay.is_none();
        }
        let Some(o) = &self.overlay else { return };
        let rect = self.target.and_then(|t| inject::target_rect(&t));
        let list = match rect {
            Some(rect) => self
                .host_ptrs
                .iter()
                .map(|(who, &(x, y))| {
                    let name = self.names.get(who).cloned().unwrap_or_else(|| who.clone());
                    let c = crate::remote_ui::pointer_color(&name);
                    OverlayPointer {
                        pos: from_norm(rect, x, y),
                        color: [c.r(), c.g(), c.b(), 255],
                        name,
                        hidden_arrow: self.host.controller() == Some(who.as_str()),
                    }
                })
                .collect(),
            None => Vec::new(),
        };
        o.set_pointers(list);
    }

    // ------------------------------------------------------------ вид

    pub fn host_view(&self) -> RcHostView {
        let now = self.now();
        RcHostView {
            pending: self.host.pending(),
            controller: self.host.controller().map(str::to_string),
            pointers: self.host.state(now).into_iter().map(|e| e.who).collect(),
            paused: self.host.paused(now),
            blocked: self.blocked.clone(),
            no_overlay: self.overlay_failed,
            drawings: !self.host_board.is_empty(),
        }
    }

    pub fn guest_views(&self) -> HashMap<String, RcGuestView> {
        self.guests
            .iter()
            .filter(|(_, g)| !matches!(g.phase(), GuestPhase::Idle) || g.upgrade_pending())
            .map(|(s, g)| {
                let d = self.drawing.as_ref().filter(|d| &d.streamer == s);
                (
                    s.clone(),
                    RcGuestView {
                        phase: g.phase().clone(),
                        layout: g.layout().to_string(),
                        paused: g.paused(),
                        upgrade_pending: g.upgrade_pending(),
                        draw_ok: g.draw() && g.session().is_some(),
                        drawing: d.is_some(),
                        keep: d.is_some_and(|d| d.keep),
                    },
                )
            })
            .collect()
    }

    pub fn pointer_views(&self) -> HashMap<String, Vec<RcPointerView>> {
        self.seen_ptrs
            .iter()
            .map(|(streamer, ptrs)| {
                let st = self.seen_states.get(streamer);
                let v = ptrs
                    .iter()
                    .map(|(who, &(x, y))| RcPointerView {
                        who: who.clone(),
                        x,
                        y,
                        controlling: st.is_some_and(|e| e.iter().any(|e| &e.who == who && e.controlling)),
                    })
                    .collect();
                (streamer.clone(), v)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::proto::{encode, InputEv, Level, Session};

    #[test]
    fn rc_dispatch_routes_by_topic() {
        let s = Session::random();
        let rc = encode(&RcMsg::Request { level: Level::Pointer });
        assert_eq!(parse_inbound(Some(proto::TOPIC_RC), &rc), Some(RcInbound::Rc(RcMsg::Request { level: Level::Pointer })));
        let p = encode(&PtrMsg { s: s.clone(), x: 0.5, y: 0.5 });
        assert!(matches!(parse_inbound(Some(proto::TOPIC_PTR), &p), Some(RcInbound::Ptr(_))));
        let i = encode(&InMsg { s, seq: 1, ev: InputEv::Key { sc: 1, ext: false, down: true } });
        assert!(matches!(parse_inbound(Some(proto::TOPIC_IN), &i), Some(RcInbound::In(_))));
        // не тот топик / мусор / чужой формат под нашим топиком
        assert_eq!(parse_inbound(Some("murmur.watch"), &rc), None);
        assert_eq!(parse_inbound(None, &rc), None);
        assert_eq!(parse_inbound(Some(proto::TOPIC_RC), b"\xff\x00"), None);
        assert_eq!(parse_inbound(Some(proto::TOPIC_IN), &rc), None);
        assert!(is_rc_topic(Some(proto::TOPIC_PTR)));
        assert!(!is_rc_topic(Some("murmur.watch")));
    }

    // ------------------------------------------------------------ рисование

    use crate::remote::draw_overlay::DrawSurface;
    use crate::remote::proto::{Btn, DrawMsg, DrawOp};
    use std::sync::{Arc, Mutex};

    type Shown = Arc<Mutex<Vec<usize>>>;
    /// Вместо окна: сколько линий просили показать.
    struct Rec(Shown);
    impl DrawSurface for Rec {
        fn show(&self, _: Option<Target>, view: DrawView, _: HashMap<String, [u8; 3]>) {
            self.0.lock().unwrap().push(view.strokes.len());
        }
    }

    const T: Option<Target> = Some(Target::Monitor(0));

    fn eng() -> (RcEngine, Shown) {
        let shown = Shown::default();
        let s = shown.clone();
        (RcEngine::headless(Box::new(inject::DryRun::default()), Box::new(move || Some(Box::new(Rec(s.clone()))))), shown)
    }
    fn none() -> HashSet<String> {
        HashSet::new()
    }
    fn entry(who: &str, controlling: bool) -> StateEntry {
        StateEntry { who: who.into(), level: Level::Control, controlling, paused: false }
    }
    /// Смотрим трансляцию `from` и получили от неё State.
    fn state(e: &mut RcEngine, from: &str, entries: Vec<StateEntry>) -> Vec<Outgoing> {
        e.start_watching(from);
        state_only(e, from, entries)
    }
    fn state_only(e: &mut RcEngine, from: &str, entries: Vec<StateEntry>) -> Vec<Outgoing> {
        e.inbound(from, "me", RcInbound::Rc(RcMsg::State { entries, layout: String::new(), draw: true }), &none())
    }
    /// Зритель «me» получил доступ у «st».
    fn guest(draw: bool) -> (RcEngine, Session) {
        let (mut e, _) = eng();
        let s = Session::random();
        e.request("st", Level::Control);
        e.inbound("st", "me", RcInbound::Rc(RcMsg::Grant { level: Level::Control, session: s.clone(), draw }), &none());
        (e, s)
    }
    /// То же, но только указка.
    fn pointer_guest() -> (RcEngine, Session) {
        let (mut e, _) = eng();
        let s = Session::random();
        e.request("st", Level::Pointer);
        e.inbound("st", "me", RcInbound::Rc(RcMsg::Grant { level: Level::Pointer, session: s.clone(), draw: true }), &none());
        (e, s)
    }
    /// Стример «me» дал доступ «a».
    fn host() -> (RcEngine, Session, Shown) {
        let (mut e, shown) = eng();
        e.set_target(T, &none());
        let s = grant(&mut e, "a");
        (e, s, shown)
    }
    fn grant(e: &mut RcEngine, who: &str) -> Session {
        e.inbound(who, "me", RcInbound::Rc(RcMsg::Request { level: Level::Control }), &none());
        let out = e.respond(who, Some(Level::Control), &none());
        out.iter()
            .find_map(|o| match proto::decode_rc(&o.payload) {
                Some(RcMsg::Grant { session, draw, .. }) => {
                    assert!(draw, "слой есть — в Grant должно быть draw");
                    Some(session)
                }
                _ => None,
            })
            .expect("grant")
    }
    fn msg(e: &mut RcEngine, from: &str, to: &str, s: Option<&Session>, op: DrawOp) {
        let m = DrawMsg { to: to.into(), s: s.cloned(), op };
        e.inbound(from, "me", parse_inbound(Some(proto::TOPIC_DRAW), &encode(&m)).expect("разбор"), &none());
    }
    fn line(id: u32) -> DrawOp {
        DrawOp::Start { id, keep: true, p: (1, 1) }
    }
    fn ops(out: &[Outgoing]) -> Vec<DrawOp> {
        out.iter().filter(|o| o.topic == proto::TOPIC_DRAW).map(|o| proto::decode_draw(&o.payload).expect("draw").op).collect()
    }
    fn count(out: &[Outgoing], topic: &str) -> usize {
        out.iter().filter(|o| o.topic == topic).count()
    }
    fn lines(e: &RcEngine, st: &str) -> usize {
        e.draw_views().get(st).map_or(0, |v| v.strokes.len())
    }
    fn mode(e: &mut RcEngine) {
        e.draw("st", "me", DrawAct::Mode(true));
        assert!(e.guest_views()["st"].drawing);
    }

    #[test]
    fn mode_needs_access_and_support() {
        let (mut e, _) = eng();
        e.draw("st", "me", DrawAct::Mode(true));
        assert!(e.draw("st", "me", DrawAct::Down { x: 0.1, y: 0.1 }).is_empty());
        let (mut e, _) = guest(false);
        e.draw("st", "me", DrawAct::Mode(true));
        assert!(!e.guest_views()["st"].draw_ok && !e.guest_views()["st"].drawing);
        let (mut e, _) = guest(true);
        assert!(e.guest_views()["st"].draw_ok);
        mode(&mut e);
        // доступ забрали — режим выключился, своих линий нет
        e.draw("st", "me", DrawAct::Down { x: 0.1, y: 0.1 });
        assert_eq!(lines(&e, "st"), 1);
        e.inbound("st", "me", RcInbound::Rc(RcMsg::Revoke), &none());
        assert_eq!(lines(&e, "st"), 0);
        assert!(e.draw("st", "me", DrawAct::Down { x: 0.1, y: 0.1 }).is_empty());
    }

    #[test]
    fn entering_releases_held_and_blocks_input() {
        let (mut e, _) = guest(true);
        e.take("st", true);
        let key = InputEv::Key { sc: 30, ext: false, down: true };
        assert_eq!(e.input("st", key).len(), 1);
        e.input("st", InputEv::Button { b: Btn::L, down: true, x: 0.5, y: 0.5 });
        assert!(e.guest_capture());
        let out = e.draw("st", "me", DrawAct::Mode(true));
        assert_eq!(count(&out, proto::TOPIC_IN), 2, "клавиша и кнопка отпущены");
        assert!(!e.guest_capture(), "клавиши не перехватываются");
        assert!(e.input("st", key).is_empty());
        assert!(e.input("st", InputEv::Wheel { dx: 0, dy: 120, x: 0.5, y: 0.5 }).is_empty());
        assert!(e.pointer("st", 0.9, 0.9).is_empty());
        assert!(e.hook(HookEvent::GuestReturn, &none()).is_empty());
        assert!(e.guests["st"].controlling(), "управление остаётся");
        e.draw("st", "me", DrawAct::Mode(false));
        assert!(e.guest_capture());
        assert_eq!(e.input("st", key).len(), 1);
    }

    /// Выход из рисования правой кнопкой: её отпускание не должно стать щелчком у друга.
    #[test]
    fn button_up_without_down_is_not_sent() {
        let (mut e, _) = guest(true);
        e.take("st", true);
        mode(&mut e);
        e.draw("st", "me", DrawAct::Mode(false));
        let up = |b| InputEv::Button { b, down: false, x: 0.5, y: 0.5 };
        assert!(e.input("st", up(Btn::R)).is_empty());
        e.input("st", InputEv::Button { b: Btn::L, down: true, x: 0.5, y: 0.5 });
        assert_eq!(e.input("st", up(Btn::L)).len(), 1);
        assert!(e.input("st", up(Btn::L)).is_empty());
    }

    #[test]
    fn drawing_sends_ping_not_pointer() {
        let (mut e, _) = guest(true);
        e.take("st", true);
        assert_eq!(e.pointer("st", 0.2, 0.2).len(), 1);
        mode(&mut e);
        for _ in 0..5 {
            e.skip(1100);
            let out = e.tick(&none());
            assert_eq!(count(&out, proto::TOPIC_PTR), 0);
            assert_eq!(ops(&out), vec![DrawOp::Ping]);
            assert_eq!(out[0].to, vec!["st".to_string()]);
        }
        // кнопка нажата, мышь стоит: повтор последней точки — всем
        e.draw("st", "me", DrawAct::Down { x: 0.5, y: 0.5 });
        e.skip(1100);
        let out = e.tick(&none());
        assert!(matches!(&ops(&out)[..], [DrawOp::Points { p, .. }] if p.len() == 1));
        assert!(out[0].to.is_empty());
    }

    /// Только с указкой: она во время рисования видна как обычно.
    #[test]
    fn pointer_only_keeps_pointer_while_drawing() {
        let (mut e, _) = guest(true);
        mode(&mut e);
        assert_eq!(e.pointer("st", 0.2, 0.2).len(), 1);
    }

    #[test]
    fn drawing_keeps_access_20s() {
        let (mut h, s, _) = host();
        h.inbound("a", "me", RcInbound::Rc(RcMsg::Take { session: s.clone(), on: true }), &none());
        msg(&mut h, "a", "me", Some(&s), line(1));
        for i in 0..40 {
            h.skip(1000);
            let op = if i < 20 { DrawOp::Points { id: 1, p: vec![(5, 5)] } } else { DrawOp::Ping };
            msg(&mut h, "a", "me", Some(&s), op);
            h.tick(&none());
            assert_eq!(h.host.controller(), Some("a"), "секунда {i}");
            assert!(!h.host_view().paused);
        }
    }

    #[test]
    fn host_accepts_and_shows() {
        let (mut h, s, shown) = host();
        assert!(!h.host_view().drawings);
        msg(&mut h, "a", "me", Some(&s), line(1));
        assert!(h.host_view().drawings);
        assert_eq!(shown.lock().unwrap().last(), Some(&1));
        let out = h.host_clear_drawings("me");
        assert_eq!(ops(&out), vec![DrawOp::HostClear]);
        assert!(out[0].to.is_empty() && out[0].reliable);
        assert!(!h.host_view().drawings);
        assert_eq!(shown.lock().unwrap().last(), Some(&0));
    }

    #[test]
    fn host_rejects() {
        let (mut h, s, _) = host();
        msg(&mut h, "x", "me", Some(&s), line(1)); // нет доступа
        msg(&mut h, "a", "me", Some(&Session::random()), line(1)); // чужая сессия
        msg(&mut h, "a", "other", Some(&s), line(1)); // чужая трансляция
        assert!(!h.host_view().drawings && h.draw_views().is_empty());
        // зритель не может стереть чужое «от имени стримера»
        msg(&mut h, "a", "me", Some(&s), line(1));
        msg(&mut h, "x", "me", None, DrawOp::HostClear);
        assert!(h.host_view().drawings);
        // новая сессия — старая не годится, открытая линия закончена
        let s2 = grant(&mut h, "a");
        assert!(h.host_board.view().strokes[0].1.ended.is_some());
        msg(&mut h, "a", "me", Some(&s), line(2));
        assert_eq!(h.host_board.view().strokes.len(), 1);
        msg(&mut h, "a", "me", Some(&s2), line(2));
        assert_eq!(h.host_board.view().strokes.len(), 2);
    }

    /// Слой не создан (старая Windows): рисование не предлагаем и не принимаем.
    #[test]
    fn host_without_surface_refuses() {
        let mut h = RcEngine::headless(Box::new(inject::DryRun::default()), Box::new(|| None));
        h.set_target(T, &none());
        h.inbound("a", "me", RcInbound::Rc(RcMsg::Request { level: Level::Pointer }), &none());
        let out = h.respond("a", Some(Level::Pointer), &none());
        let Some(RcMsg::Grant { session, draw, .. }) = proto::decode_rc(&out[0].payload) else { panic!("grant") };
        assert!(!draw);
        msg(&mut h, "a", "me", Some(&session), line(1));
        assert!(!h.host_view().drawings);
    }

    #[test]
    fn every_reset_clears_host() {
        type Reset = fn(&mut RcEngine);
        let resets: [(&str, Reset); 6] = [
            ("забрать", |e| drop(e.revoke_all(&none()))),
            ("Ctrl+Alt+Пробел", |e| drop(e.hook(HookEvent::Panic, &none()))),
            ("смена трансляции", |e| drop(e.set_target(Some(Target::Window(7)), &none()))),
            ("конец трансляции", |e| drop(e.set_target(None, &none()))),
            ("рисующий вышел", |e| drop(e.left("a", &none()))),
            ("вышли из канала", |e| e.leave_room()),
        ];
        for (name, reset) in resets {
            let (mut h, s, _) = host();
            msg(&mut h, "a", "me", Some(&s), line(1));
            assert!(h.host_view().drawings);
            reset(&mut h);
            assert!(!h.host_view().drawings, "{name}");
            msg(&mut h, "a", "me", Some(&s), line(2));
            assert!(!h.host_view().drawings, "{name}: старая сессия");
        }
    }

    #[test]
    fn host_pause_keeps_drawing() {
        let (mut h, s, _) = host();
        h.inbound("a", "me", RcInbound::Rc(RcMsg::Take { session: s.clone(), on: true }), &none());
        h.hook(HookEvent::RealInput, &none());
        assert!(h.host_view().paused);
        msg(&mut h, "a", "me", Some(&s), line(1));
        assert!(h.host_view().drawings);
    }

    #[test]
    fn viewer_rejects() {
        let (mut e, _) = eng();
        let s = Session::random();
        msg(&mut e, "a", "st", Some(&s), line(1));
        assert_eq!(lines(&e, "st"), 0, "State ещё не было");
        state(&mut e, "st", vec![entry("a", false)]);
        msg(&mut e, "b", "st", Some(&s), line(1));
        assert_eq!(lines(&e, "st"), 0, "b без доступа");
        msg(&mut e, "a", "st", Some(&s), line(1));
        assert_eq!(lines(&e, "st"), 1);
        msg(&mut e, "a", "st", None, DrawOp::HostClear);
        assert_eq!(lines(&e, "st"), 1, "HostClear не от стримера");
        msg(&mut e, "st", "st", None, DrawOp::HostClear);
        assert_eq!(lines(&e, "st"), 0);
    }

    #[test]
    fn state_removes_lines() {
        let (mut e, _) = eng();
        let s = Session::random();
        state(&mut e, "st", vec![entry("a", false), entry("b", false)]);
        msg(&mut e, "a", "st", Some(&s), line(1));
        msg(&mut e, "b", "st", Some(&s), line(1));
        state(&mut e, "st", vec![entry("b", false)]);
        assert_eq!(lines(&e, "st"), 1);
        e.left("b", &none());
        assert_eq!(lines(&e, "st"), 0);
        state(&mut e, "st", vec![entry("a", false)]);
        msg(&mut e, "a", "st", Some(&s), line(2));
        e.left("st", &none());
        assert_eq!(lines(&e, "st"), 0);
    }

    #[test]
    fn rewatch_starts_clean() {
        let (mut e, _) = eng();
        let s = Session::random();
        state(&mut e, "st", vec![entry("a", false)]);
        msg(&mut e, "a", "st", Some(&s), line(1));
        e.stop_watching("st");
        assert_eq!(lines(&e, "st"), 0);
        msg(&mut e, "a", "st", Some(&s), line(2));
        assert_eq!(lines(&e, "st"), 0, "пока не смотрим — не копим");
        state(&mut e, "st", vec![entry("a", false)]);
        msg(&mut e, "a", "st", Some(&s), line(3));
        assert_eq!(lines(&e, "st"), 1);
        // свой режим тоже выключается
        let (mut e, _) = guest(true);
        mode(&mut e);
        e.stop_watching("st");
        assert!(!e.guest_views()["st"].drawing);
    }

    /// Доступ есть, но уже не смотрим: стример шлёт State и нам. Чужие линии не копим — иначе после конца
    /// трансляции (придёт только Revoke) они всплыли бы на следующей.
    #[test]
    fn granted_non_watcher_keeps_nothing() {
        let (mut e, _) = guest(true);
        let s = Session::random();
        state(&mut e, "st", vec![entry("me", false), entry("b", false)]);
        msg(&mut e, "b", "st", Some(&s), line(1));
        assert_eq!(lines(&e, "st"), 1);
        e.stop_watching("st");
        state_only(&mut e, "st", vec![entry("me", false), entry("b", false)]);
        msg(&mut e, "b", "st", Some(&s), line(2));
        assert_eq!(lines(&e, "st"), 0);
        assert!(e.guest_views()["st"].draw_ok, "сам доступ остаётся");
        e.inbound("st", "me", RcInbound::Rc(RcMsg::Revoke), &none());
        e.start_watching("st");
        msg(&mut e, "b", "st", Some(&s), line(3));
        assert_eq!(lines(&e, "st"), 0, "старый State не даёт прав");
    }

    /// Перезапуск с тем же источником (другое качество) set_target не замечает: рисунки стираются отдельно, доступ остаётся.
    /// После обрыва связи список просматриваемых у Murmur прежний: указки и линии должны вернуться с новым State.
    #[test]
    fn watched_survives_reconnect() {
        let (mut e, _) = eng();
        let s = Session::random();
        state(&mut e, "st", vec![entry("a", false)]);
        msg(&mut e, "a", "st", Some(&s), line(1));
        e.leave_room();
        assert_eq!(lines(&e, "st"), 0);
        state_only(&mut e, "st", vec![entry("a", false)]);
        msg(&mut e, "a", "st", Some(&s), line(2));
        assert_eq!(lines(&e, "st"), 1);
        // вышли из канала насовсем
        e.forget_watching();
        state_only(&mut e, "st", vec![entry("a", false)]);
        msg(&mut e, "a", "st", Some(&s), line(3));
        assert_eq!(lines(&e, "st"), 0);
    }

    #[test]
    fn stopping_stream_clears_drawings_keeps_access() {
        let (mut h, s, shown) = host();
        msg(&mut h, "a", "me", Some(&s), line(1));
        let out = h.stream_stopping("me");
        assert_eq!(ops(&out), vec![DrawOp::HostClear]);
        assert!(!h.host_view().drawings);
        assert_eq!(shown.lock().unwrap().last(), Some(&0));
        assert_eq!(h.host_view().pointers, vec!["a".to_string()]);
        h.revoke_all(&none());
        assert!(h.stream_stopping("me").is_empty(), "доступа ни у кого нет — слать некому");
    }

    #[test]
    fn too_close_points_skipped() {
        let (mut e, _) = guest(true);
        mode(&mut e);
        e.draw("st", "me", DrawAct::Down { x: 0.5, y: 0.5 });
        e.draw("st", "me", DrawAct::Move { x: 0.5002, y: 0.5 });
        assert_eq!(e.draw_views()["st"].strokes[0].1.pts.len(), 1);
        e.draw("st", "me", DrawAct::Move { x: 0.5002, y: 0.501 });
        assert_eq!(e.draw_views()["st"].strokes[0].1.pts.len(), 2);
    }

    /// Очень частая мышь: за 33 мс — не больше одного сообщения, у себя видно столько же, сколько у остальных.
    #[test]
    fn one_message_per_batch() {
        let (mut e, _) = guest(true);
        mode(&mut e);
        e.draw("st", "me", DrawAct::Down { x: 0.0, y: 0.0 });
        // время стоит на месте: пачка отправится только при Up
        let frozen = e.now();
        for i in 1..=60u16 {
            e.add_point((i * 100, 0), frozen);
        }
        let got = ops(&e.draw("st", "me", DrawAct::Up));
        assert!(matches!(&got[..], [DrawOp::Points { p, .. }, DrawOp::End { .. }] if p.len() == MAX_BATCH), "{}", got.len());
        assert_eq!(e.draw_views()["st"].strokes[0].1.pts.len(), 1 + MAX_BATCH);
    }

    #[test]
    fn batches_every_33ms() {
        let (mut e, _) = guest(true);
        mode(&mut e);
        let out = e.draw("st", "me", DrawAct::Down { x: 0.0, y: 0.0 });
        assert!(matches!(ops(&out)[..], [DrawOp::Start { keep: false, .. }]));
        assert!(out[0].to.is_empty() && out[0].reliable, "линии — всем");
        let mut sent = Vec::new();
        for i in 1..=10 {
            sent.extend(ops(&e.draw("st", "me", DrawAct::Move { x: i as f32 / 100.0, y: 0.0 })));
        }
        assert!(sent.is_empty(), "до 33 мс ничего не уходит");
        assert_eq!(e.draw_views()["st"].strokes[0].1.pts.len(), 11, "своя линия видна сразу");
        e.skip(40);
        let got = ops(&e.draw("st", "me", DrawAct::Move { x: 0.5, y: 0.0 }));
        assert!(matches!(&got[..], [DrawOp::Points { p, .. }] if p.len() == 11));
        // та же точка не повторяется; остаток уходит перед End
        e.draw("st", "me", DrawAct::Move { x: 0.5, y: 0.0 });
        e.draw("st", "me", DrawAct::Move { x: 0.6, y: 0.0 });
        let got = ops(&e.draw("st", "me", DrawAct::Up));
        assert!(matches!(&got[..], [DrawOp::Points { p, .. }, DrawOp::End { .. }] if p.len() == 1), "{got:?}");
        assert!(e.draw("st", "me", DrawAct::Move { x: 0.7, y: 0.0 }).is_empty());
        // 📌 — для следующей линии; «Стереть» — свои
        e.draw("st", "me", DrawAct::Keep(true));
        assert!(e.guest_views()["st"].keep);
        let out = e.draw("st", "me", DrawAct::Down { x: 0.0, y: 0.0 });
        assert!(matches!(ops(&out)[..], [DrawOp::Start { keep: true, .. }]));
        assert_eq!(ops(&e.draw("st", "me", DrawAct::Clear)), vec![DrawOp::Clear]);
        assert_eq!(lines(&e, "st"), 0);
        assert!(e.draw("st", "me", DrawAct::Move { x: 0.9, y: 0.0 }).is_empty(), "стёртая линия не продолжается");
        // при новом входе 📌 выключена
        e.draw("st", "me", DrawAct::Mode(false));
        mode(&mut e);
        assert!(!e.guest_views()["st"].keep);
    }

    #[test]
    fn splits_before_2000_points() {
        let (mut e, _) = guest(true);
        mode(&mut e);
        let mut sent = ops(&e.draw("st", "me", DrawAct::Down { x: 0.0, y: 0.0 }));
        for i in 1..=2500 {
            e.skip(5);
            sent.extend(ops(&e.draw("st", "me", DrawAct::Move { x: i as f32 / 2500.0, y: 0.5 + 0.1 * (i % 2) as f32 })));
        }
        sent.extend(ops(&e.draw("st", "me", DrawAct::Up)));
        assert_eq!(sent.iter().filter(|o| matches!(o, DrawOp::Start { .. })).count(), 2);
        assert_eq!(sent.iter().filter(|o| matches!(o, DrawOp::End { .. })).count(), 2);
        let v = e.draw_views()["st"].clone();
        let (a, b) = (&v.strokes[0].1.pts, &v.strokes[1].1.pts);
        assert_eq!(a.len(), 2000);
        assert_eq!(a.last(), b.first(), "без разрыва");
        assert_eq!(a.len() + b.len() - 1, 2501, "точки не потеряны");
    }

    #[test]
    fn focus_loss_ends_line_not_mode() {
        let (mut e, _) = guest(true);
        mode(&mut e);
        e.draw("st", "me", DrawAct::Down { x: 0.0, y: 0.0 });
        assert!(matches!(ops(&e.set_focus(false))[..], [DrawOp::End { .. }]));
        assert!(e.guest_views()["st"].drawing);
    }

    /// Новое разрешение посреди линии: линия закончена (и у зрителей), режим остаётся, дальше — новая сессия.
    #[test]
    fn new_session_ends_line_keeps_mode() {
        let (mut e, _) = pointer_guest();
        mode(&mut e);
        e.draw("st", "me", DrawAct::Down { x: 0.0, y: 0.0 });
        let s2 = Session::random();
        // просьба об управлении поверх указки — так и приходит новая сессия
        e.request("st", Level::Control);
        let out = e.inbound("st", "me", RcInbound::Rc(RcMsg::Grant { level: Level::Control, session: s2.clone(), draw: true }), &none());
        assert!(matches!(ops(&out)[..], [DrawOp::End { .. }]));
        assert!(e.guest_views()["st"].drawing);
        let out = e.draw("st", "me", DrawAct::Down { x: 0.1, y: 0.1 });
        assert_eq!(proto::decode_draw(&out[0].payload).unwrap().s, Some(s2));
    }

    #[test]
    fn drawing_returns_pointer_of_other_streamer() {
        let (mut e, _) = guest(true);
        e.request("st2", Level::Control);
        e.inbound("st2", "me", RcInbound::Rc(RcMsg::Grant { level: Level::Control, session: Session::random(), draw: true }), &none());
        e.take("st2", true);
        let out = e.draw("st", "me", DrawAct::Mode(true));
        assert!(out.iter().any(|o| o.to == vec!["st2".to_string()]
            && matches!(proto::decode_rc(&o.payload), Some(RcMsg::Take { on: false, .. }))));
        assert!(!e.guests["st2"].controlling());
        // взяли управление — рисование выключено
        e.take("st2", true);
        assert!(!e.guest_views()["st"].drawing);
    }

    // ------------------------------------------------------------ хуки не встали

    use std::sync::atomic::{AtomicBool, Ordering};

    /// Стример, у которого хуки встают, только пока `ok` = true.
    fn host_hooks(ok: Arc<AtomicBool>) -> RcEngine {
        let mut e = RcEngine::headless(Box::new(inject::DryRun::default()), Box::new(|| None));
        e.start_hooks = Box::new(move |_| ok.load(Ordering::Relaxed).then(|| Box::new(NoopHooks) as Box<dyn InputHooks>));
        e.set_target(T, &none());
        e
    }
    fn answer(out: &[Outgoing], to: &str) -> Vec<RcMsg> {
        out.iter().filter(|o| o.to == vec![to.to_string()]).filter_map(|o| proto::decode_rc(&o.payload)).collect()
    }

    #[test]
    fn control_denied_without_hooks() {
        let ok = Arc::new(AtomicBool::new(false));
        let mut e = host_hooks(ok.clone());
        e.inbound("a", "me", RcInbound::Rc(RcMsg::Request { level: Level::Control }), &none());
        let out = e.respond("a", Some(Level::Control), &none());
        let msgs = answer(&out, "a");
        assert!(msgs.contains(&RcMsg::Deny), "гость получает отказ: {msgs:?}");
        assert!(!msgs.iter().any(|m| matches!(m, RcMsg::Grant { .. })));
        assert!(!e.host.has_grant("a"));
        assert!(e.host_view().pending.is_empty());
        assert_eq!(e.notice.as_ref().map(|(t, _)| t.as_str()), Some(NO_HOOKS));
        // Take без доступа ничего не даёт
        let s = Session::random();
        e.inbound("a", "me", RcInbound::Rc(RcMsg::Take { session: s, on: true }), &none());
        assert_eq!(e.host_view().controller, None);
        // хуки поднялись — следующий запрос выдаётся
        ok.store(true, Ordering::Relaxed);
        e.inbound("a", "me", RcInbound::Rc(RcMsg::Request { level: Level::Control }), &none());
        let out = e.respond("a", Some(Level::Control), &none());
        assert!(answer(&out, "a").iter().any(|m| matches!(m, RcMsg::Grant { level: Level::Control, .. })));
        assert!(e.hooks.is_some());
    }

    #[test]
    fn pointer_works_without_hooks() {
        let mut e = host_hooks(Arc::new(AtomicBool::new(false)));
        e.inbound("a", "me", RcInbound::Rc(RcMsg::Request { level: Level::Pointer }), &none());
        let out = e.respond("a", Some(Level::Pointer), &none());
        let s = answer(&out, "a")
            .into_iter()
            .find_map(|m| match m {
                RcMsg::Grant { level: Level::Pointer, session, .. } => Some(session),
                _ => None,
            })
            .expect("указка выдаётся и без хуков");
        assert!(e.hooks.is_none());
        assert!(e.inbound("a", "me", RcInbound::Ptr(PtrMsg { s: s.clone(), x: 0.5, y: 0.5 }), &none()).is_empty());
        assert_eq!(e.host_view().pointers, vec!["a".to_string()]);
        // повышение до управления без хуков — отказ, указка остаётся
        e.inbound("a", "me", RcInbound::Rc(RcMsg::Take { session: s.clone(), on: true }), &none());
        assert_eq!(e.host_view().pending, vec![("a".to_string(), Level::Control)]);
        let out = e.respond("a", Some(Level::Control), &none());
        assert!(answer(&out, "a").contains(&RcMsg::Deny));
        assert_eq!(e.host.state(e.now()).iter().map(|x| (x.who.as_str(), x.level)).collect::<Vec<_>>(), vec![("a", Level::Pointer)]);
        e.inbound("a", "me", RcInbound::Rc(RcMsg::Take { session: s, on: true }), &none());
        assert_eq!(e.host_view().controller, None);
    }

    #[test]
    fn input_dropped_if_hooks_gone() {
        let (mut e, s, _) = host();
        e.inbound("a", "me", RcInbound::Rc(RcMsg::Take { session: s.clone(), on: true }), &none());
        assert_eq!(e.host_view().controller.as_deref(), Some("a"));
        e.hooks = None;
        let m = InMsg { s, seq: 1, ev: InputEv::Key { sc: 0x1E, ext: false, down: true } };
        assert!(e.inbound("a", "me", RcInbound::In(m), &none()).is_empty());
        assert!(e.host_held.release_all().is_empty(), "ввод не выполнен — ничего не зажато");
    }
}

//! Диаг-сборка (шаг B1): замеры памяти вокруг PIP и видео — утечка до 33 ГБ у зрителя стрима при сворачивании.
//! Строка «ДИАГ mem» раз в 5 с пишется из своего потока, поэтому видна и когда UI-поток не рисует (окно свёрнуто).
//! «Ждут загрузки» — фактическое число кадров в VideoHub до передачи в egui.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::video::VideoHub;

const PERIOD: Duration = Duration::from_secs(5);

// счётчики с запуска
static PUTS: AtomicU64 = AtomicU64::new(0);
static PUT_BYTES: AtomicU64 = AtomicU64::new(0);
static NEW_TEX: AtomicU64 = AtomicU64::new(0);
static LOGIC_TICKS: AtomicU64 = AtomicU64::new(0);
static PIP_OPENED: AtomicU64 = AtomicU64::new(0);
static PIP_CLOSED: AtomicU64 = AtomicU64::new(0);
// PIP-окно ОС: показано в текущем проходе / было ли в прошлом
static PIP_SHOWN: AtomicBool = AtomicBool::new(false);
static PIP_WAS: AtomicBool = AtomicBool::new(false);
// состояние главного окна: 0 — неизвестно, 1 — нет, 2 — да
static MINIMIZED: AtomicU8 = AtomicU8::new(0);
static FOCUSED: AtomicU8 = AtomicU8::new(0);
static VIEWPORTS: AtomicU64 = AtomicU64::new(0);
static CHAT_QUEUE: Mutex<Weak<AtomicUsize>> = Mutex::new(Weak::new());

pub fn watch_chat_queue(counter: &Arc<AtomicUsize>) {
    *CHAT_QUEUE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(counter);
}

fn queue_len() -> usize {
    CHAT_QUEUE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).upgrade().map_or(0, |n| n.load(Relaxed))
}

#[derive(Clone, Copy, Default)]
struct Stages {
    last: Option<&'static str>,
    active: Option<(&'static str, Instant)>,
}

static STAGES: Mutex<Stages> = Mutex::new(Stages { last: None, active: None });

impl Stages {
    fn stalled(self, now: Instant) -> bool {
        self.active.is_some_and(|(_, since)| now.saturating_duration_since(since) > Duration::from_secs(3))
    }

    fn summary(self, now: Instant) -> String {
        let last = self.last.unwrap_or("нет");
        match self.active {
            Some((name, since)) => format!("завершён {last}, выполняется {name} {} мс", now.saturating_duration_since(since).as_millis()),
            None => format!("завершён {last}, простой"),
        }
    }
}

/// Только постоянные имена этапов UI. Блокировку на время работы этапа не держим.
#[must_use]
pub struct StageGuard<'a>(&'a Mutex<Stages>);

pub fn stage(name: &'static str) -> StageGuard<'static> {
    begin_stage(&STAGES, name, Instant::now())
}

fn begin_stage<'a>(stages: &'a Mutex<Stages>, name: &'static str, now: Instant) -> StageGuard<'a> {
    stages.lock().unwrap_or_else(std::sync::PoisonError::into_inner).active = Some((name, now));
    StageGuard(stages)
}

impl StageGuard<'_> {
    pub fn switch(&mut self, name: &'static str) {
        let mut stages = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((previous, _)) = stages.active.replace((name, Instant::now())) {
            stages.last = Some(previous);
        }
    }
}

impl Drop for StageGuard<'_> {
    fn drop(&mut self) {
        let mut stages = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((name, _)) = stages.active.take() {
            stages.last = Some(name);
        }
    }
}

fn tri(v: Option<bool>) -> u8 {
    match v {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    }
}

fn tri_str(v: u8) -> &'static str {
    match v {
        1 => "нет",
        2 => "да",
        _ => "?",
    }
}

fn mb(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

/// Поток замеров. Вызывать один раз при создании приложения.
pub fn start(ctx: egui::Context, video: VideoHub) {
    log::info!("ДИАГ mem: замеры памяти раз в {} с", PERIOD.as_secs());
    let _ = std::thread::Builder::new().name("murmur-diag-mem".into()).spawn(move || {
        let (mut puts0, mut bytes0, mut logic0, mut pass0) = (0u64, 0u64, 0u64, ctx.cumulative_pass_nr_for(egui::ViewportId::ROOT));
        let mut sample_at = Instant::now();
        loop {
            std::thread::sleep(PERIOD);
            let p = process();
            let stages = *STAGES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let now = Instant::now();
            let queued = queue_len();
            // Застрявший UI может удерживать блокировки egui или VideoHub.
            if stages.stalled(now) {
                log::info!(
                    "ДИАГ mem: private {} МБ, рабочий набор {} МБ | UI {} | событий в очереди {} | пропущен опрос egui и VideoHub",
                    mb(p.private), mb(p.working), stages.summary(now), queued,
                );
                continue;
            }
            let (tex_n, tex_b, vid_n, vid_b) = {
                let tm = ctx.tex_manager();
                let tm = tm.read();
                let mut r = (tm.num_allocated(), 0u64, 0usize, 0u64);
                for (_, m) in tm.allocated() {
                    r.1 += m.bytes_used() as u64;
                    if m.name.starts_with("stream-") {
                        r.2 += 1;
                        r.3 += m.bytes_used() as u64;
                    }
                }
                r
            };
            let (slots, slot_b, pending, pending_b) = video.diag_slots();
            let (puts, bytes, logic, pass) =
                (PUTS.load(Relaxed), PUT_BYTES.load(Relaxed), LOGIC_TICKS.load(Relaxed), ctx.cumulative_pass_nr_for(egui::ViewportId::ROOT));
            let secs = sample_at.elapsed().as_secs_f64().round() as u64;
            sample_at = Instant::now();
            log::info!(
                "ДИАГ mem: private {} МБ, рабочий набор {} МБ, дескрипторов {}, GDI {}, USER {} | окон egui {}, текстур {} ({} МБ), видео {} ({} МБ) | VideoHub слотов {} ({} МБ), кадров за {secs} с {} ({} МБ), новых текстур всего {}, ждут загрузки {} ({} МБ) | проходов UI за {secs} с {}, тиков logic {} | PIP-окно {}, открыто {} / закрыто {} | свёрнут {}, в фокусе {} | UI {} | событий в очереди {}",
                mb(p.private),
                mb(p.working),
                p.handles,
                p.gdi,
                p.user,
                VIEWPORTS.load(Relaxed),
                tex_n,
                mb(tex_b),
                vid_n,
                mb(vid_b),
                slots,
                mb(slot_b as u64),
                puts - puts0,
                mb(bytes - bytes0),
                NEW_TEX.load(Relaxed),
                pending,
                mb(pending_b as u64),
                pass - pass0,
                logic - logic0,
                if PIP_WAS.load(Relaxed) { "открыто" } else { "нет" },
                PIP_OPENED.load(Relaxed),
                PIP_CLOSED.load(Relaxed),
                tri_str(MINIMIZED.load(Relaxed)),
                tri_str(FOCUSED.load(Relaxed)),
                stages.summary(now),
                queued,
            );
            (puts0, bytes0, logic0, pass0) = (puts, bytes, logic, pass);
        }
    });
}

/// Каждый вызов `App::logic` (и в проходе UI, и когда окно свёрнуто и egui рисовать не даёт).
pub fn on_logic(ctx: &egui::Context) {
    LOGIC_TICKS.fetch_add(1, Relaxed);
    let (min, foc, n) = ctx.input(|i| (i.viewport().minimized, i.viewport().focused, i.raw.viewports.len()));
    MINIMIZED.store(tri(min), Relaxed);
    FOCUSED.store(tri(foc), Relaxed);
    VIEWPORTS.store(n as u64, Relaxed);
}

/// Начало `App::ui` (только полный проход): итог прошлого прохода по PIP-окну. egui закрывает окно,
/// которое в проходе не показали, — смена «показано/нет» и есть создание/закрытие окна ОС.
pub fn on_ui() {
    let shown = PIP_SHOWN.swap(false, Relaxed);
    let was = PIP_WAS.swap(shown, Relaxed);
    if shown && !was {
        let n = PIP_OPENED.fetch_add(1, Relaxed) + 1;
        log::info!("ДИАГ PIP: окно ОС создано (#{n})");
    } else if !shown && was {
        let n = PIP_CLOSED.fetch_add(1, Relaxed) + 1;
        log::info!("ДИАГ PIP: окно ОС закрыто (#{n})");
    }
}

/// PIP показан отдельным окном ОС в этом проходе.
pub fn pip_shown() {
    PIP_SHOWN.store(true, Relaxed);
}

pub fn on_put(bytes: u64) {
    PUTS.fetch_add(1, Relaxed);
    PUT_BYTES.fetch_add(bytes, Relaxed);
}

pub fn on_texture() {
    NEW_TEX.fetch_add(1, Relaxed);
}

#[derive(Default)]
struct Proc {
    private: u64,
    working: u64,
    handles: u32,
    gdi: u32,
    user: u32,
}

#[cfg(test)]
pub fn private_mb() -> u64 {
    mb(process().private)
}

fn process() -> Proc {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::{GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources, GetProcessHandleCount};
    let mut p = Proc::default();
    unsafe {
        let h = GetCurrentProcess();
        let mut c: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        c.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if K32GetProcessMemoryInfo(h, (&raw mut c).cast::<PROCESS_MEMORY_COUNTERS>(), c.cb) != 0 {
            p.private = c.PrivateUsage as u64;
            p.working = c.WorkingSetSize as u64;
        }
        GetProcessHandleCount(h, &mut p.handles);
        p.gdi = GetGuiResources(h, GR_GDIOBJECTS);
        p.user = GetGuiResources(h, GR_USEROBJECTS);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_after_logic_does_not_count_as_stall() {
        let stages = Mutex::new(Stages::default());
        let now = Instant::now();
        drop(begin_stage(&stages, "logic", now));
        assert!(!stages.lock().unwrap().stalled(now + Duration::from_secs(60)));
        assert_eq!(stages.lock().unwrap().summary(now + Duration::from_secs(60)), "завершён logic, простой");
    }

    #[test]
    fn stalled_stage_reports_elapsed_and_previous_completion() {
        let stages = Mutex::new(Stages::default());
        let start = Instant::now();
        for name in ["events", "pip"] {
            let mut running = begin_stage(&stages, "logic", start);
            running.switch(name);
            let snapshot = *stages.try_lock().unwrap();
            let since = snapshot.active.unwrap().1;
            assert!(!snapshot.stalled(since + Duration::from_secs(3)));
            assert!(snapshot.stalled(since + Duration::from_secs(13)));
            assert_eq!(snapshot.last, Some("logic"));
            assert_eq!(snapshot.summary(since + Duration::from_secs(13)), format!("завершён logic, выполняется {name} 13000 мс"));
            drop(running);
            assert_eq!(stages.lock().unwrap().last, Some(name));
        }
    }

    #[test]
    fn process_counters_nonzero() {
        let p = process();
        assert!(p.private > 0 && p.working > 0 && p.handles > 0, "private {} working {} handles {}", p.private, p.working, p.handles);
    }

    /// Почему нельзя вызывать set_partial из потока приёма: пока окно свёрнуто, eframe зовёт только `run_logic`,
    /// а обновления текстур забирает лишь полный проход — каждый `set_partial` кадра видео копится целиком.
    #[test]
    fn logic_only_keeps_texture_deltas() {
        let ctx = egui::Context::default();
        let img = || egui::ColorImage::new([64, 36], vec![egui::Color32::BLACK; 64 * 36]);
        let mut tex = ctx.load_texture("stream-neo", img(), egui::TextureOptions::LINEAR);
        ctx.run_ui(egui::RawInput::default(), |_| {}).textures_delta.clear();
        for _ in 0..10 {
            tex.set_partial([0, 0], img(), egui::TextureOptions::LINEAR);
            let _ = ctx.run_logic(&egui::RawInput::default(), |_| {});
        }
        let mut d = ctx.tex_manager().write().take_delta();
        assert_eq!(d.set.get(&tex.id()).map_or(0, |v| v.len()), 10);
        d.clear();
    }
}

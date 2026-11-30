//! Слой рисования у стримера: прозрачное окно поверх транслируемого экрана или окна.
//! Мышь проходит насквозь, фокус не берёт, в захват экрана не попадает. Одно окно в своём потоке;
//! пока линий нет, оно скрыто, а картинка не занимает память.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke as Pen, Transform};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, HBITMAP, HDC, HGDIOBJ, SelectObject,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetWindowDisplayAffinity, HWND_TOPMOST,
    KillTimer, MSG, PostThreadMessageW, RegisterClassW, SW_HIDE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_SHOWWINDOW, SetTimer,
    SetWindowDisplayAffinity, SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA, UPDATELAYEREDWINDOWINFO,
    UpdateLayeredWindowIndirect, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_QUIT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::draw::{DrawView, Stroke};
use super::geom::ScreenRect;
use super::inject::{self, Target};
use super::proto::{Pt, unquant};

const WM_SYNC: u32 = WM_APP + 1;
/// Не больше 30 кадров в секунду.
const FRAME_MS: u32 = 33;

/// Куда движок отдаёт линии для показа на экране стримера.
pub trait DrawSurface: Send {
    /// `colors`: identity рисующего → RGB. Пустой `view` или `target: None` — ничего не показывать.
    fn show(&self, target: Option<Target>, view: DrawView, colors: HashMap<String, [u8; 3]>);
}

// ---------------------------------------------------------------- рисование в память

/// Область картинки в пикселях.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Area {
    fn union(self, o: Area) -> Area {
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        let (r, b) = ((self.x + self.w).max(o.x + o.w), (self.y + self.h).max(o.y + o.h));
        Area { x, y, w: r - x, h: b - y }
    }

    fn touches(self, o: Area) -> bool {
        self.x < o.x + o.w && o.x < self.x + self.w && self.y < o.y + o.h && o.y < self.y + self.h
    }
}

/// Толщина линии по высоте картинки.
pub fn line_width(height: f32) -> f32 {
    (height / 270.0).max(2.0)
}

/// Толщина вместе с тёмной обводкой.
pub fn outline_width(line: f32) -> f32 {
    line + (line * 0.5).max(2.0)
}

fn pos(p: Pt, size: (u32, u32)) -> (f32, f32) {
    let (x, y) = unquant(p);
    (x * size.0 as f32, y * size.1 as f32)
}

/// Область, которую занимают точки линии начиная с `from` (с обводкой и сглаживанием).
pub fn bounds(s: &Stroke, from: usize, size: (u32, u32)) -> Area {
    let pad = outline_width(line_width(size.1 as f32)) / 2.0 + 2.0;
    let (mut l, mut t, mut r, mut b) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for p in s.pts.iter().skip(from.min(s.pts.len().saturating_sub(1))) {
        let (x, y) = pos(*p, size);
        (l, t, r, b) = (l.min(x), t.min(y), r.max(x), b.max(y));
    }
    let lo = |v: f32, max: u32| ((v - pad).floor().max(0.0) as u32).min(max);
    let hi = |v: f32, max: u32| ((v + pad).ceil().max(0.0) as u32).min(max);
    let (x, y) = (lo(l, size.0), lo(t, size.1));
    Area { x, y, w: hi(r, size.0).saturating_sub(x), h: hi(b, size.1).saturating_sub(y) }
}

/// Часть `area` картинки размера `size` со всеми линиями (RGBA, умноженные на альфу).
/// `stop` спрашиваем перед каждой линией и между её обводкой и цветом: true — кадр больше не нужен, вернуть None.
pub fn render(
    view: &DrawView,
    colors: &HashMap<String, [u8; 3]>,
    size: (u32, u32),
    area: Area,
    now: Instant,
    stop: &dyn Fn() -> bool,
) -> Option<Pixmap> {
    let mut pm = Pixmap::new(area.w, area.h)?;
    let line = line_width(size.1 as f32);
    let shift = Transform::from_translate(-(area.x as f32), -(area.y as f32));
    for (who, s) in &view.strokes {
        if stop() {
            return None;
        }
        let alpha = s.alpha(now);
        if alpha <= 0.0 || !bounds(s, 0, size).touches(area) {
            continue;
        }
        let [r, g, b] = colors.get(who).copied().unwrap_or([255, 255, 255]);
        let dot = s.pts.iter().all(|p| *p == s.pts[0]);
        let passes = [
            (outline_width(line), Color::from_rgba8(0, 0, 0, (150.0 * alpha) as u8)),
            (line, Color::from_rgba8(r, g, b, (255.0 * alpha) as u8)),
        ];
        for (width, color) in passes {
            // длинный зигзаг на 4K рисуется десятые доли секунды
            if stop() {
                return None;
            }
            let mut paint = Paint { anti_alias: true, ..Paint::default() };
            paint.set_color(color);
            let (x0, y0) = pos(s.pts[0], size);
            if dot {
                if let Some(path) = PathBuilder::from_circle(x0, y0, width / 2.0) {
                    pm.fill_path(&path, &paint, FillRule::Winding, shift, None);
                }
                continue;
            }
            let mut pb = PathBuilder::new();
            pb.move_to(x0, y0);
            for p in &s.pts[1..] {
                let (x, y) = pos(*p, size);
                pb.line_to(x, y);
            }
            if let Some(path) = pb.finish() {
                let pen = Pen { width, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Pen::default() };
                pm.stroke_path(&path, &paint, &pen, shift, None);
            }
        }
    }
    Some(pm)
}

/// Что показано: по этому решаем, какую область перерисовать.
#[derive(Debug, Clone)]
struct Shown {
    who: String,
    stroke: Arc<Stroke>,
    len: usize,
    alpha: u8,
    color: Option<[u8; 3]>,
}

fn shown(view: &DrawView, colors: &HashMap<String, [u8; 3]>, now: Instant) -> Vec<Shown> {
    view.strokes
        .iter()
        .map(|(who, s)| Shown {
            who: who.clone(),
            stroke: s.clone(),
            len: s.pts.len(),
            alpha: (s.alpha(now) * 255.0) as u8,
            color: colors.get(who).copied(),
        })
        .collect()
}

/// Изменившаяся область; None — перерисовывать нечего.
fn dirty(old: &[Shown], new: &[Shown], size: (u32, u32)) -> Option<Area> {
    let key = |s: &Shown| (s.who.clone(), s.stroke.id);
    let was: HashMap<_, _> = old.iter().map(|s| (key(s), s)).collect();
    let is: HashSet<_> = new.iter().map(key).collect();
    // одинаковые номера линий бывают только у чужого клиента-нарушителя — перерисовать всё
    if was.len() != old.len() || is.len() != new.len() {
        return Some(Area { x: 0, y: 0, w: size.0, h: size.1 });
    }
    let mut area: Option<Area> = None;
    let mut add = |a: Area| area = Some(area.map_or(a, |x| x.union(a)));
    for s in new {
        match was.get(&key(s)) {
            Some(o) if o.alpha == s.alpha && o.color == s.color && o.stroke.pts[0] == s.stroke.pts[0] && o.len <= s.len => {
                if o.len < s.len {
                    // новый отрезок начинается в последней старой точке (её круглый конец становится стыком)
                    add(bounds(&s.stroke, o.len.saturating_sub(1), size));
                }
            }
            Some(o) => {
                add(bounds(&o.stroke, 0, size));
                add(bounds(&s.stroke, 0, size));
            }
            None => add(bounds(&s.stroke, 0, size)),
        }
    }
    for o in old.iter().filter(|o| !is.contains(&key(o))) {
        add(bounds(&o.stroke, 0, size));
    }
    area.filter(|a| a.w > 0 && a.h > 0)
}

// ---------------------------------------------------------------- окно

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn is_excluded(h: HWND) -> bool {
    let mut aff = 0u32;
    unsafe { GetWindowDisplayAffinity(h, &mut aff) != 0 && aff == WDA_EXCLUDEFROMCAPTURE }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn create_window() -> Option<HWND> {
    let class = wide("MurmurRcDraw");
    let h = unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: GetModuleHandleW(std::ptr::null()),
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.as_ptr(),
            wide("murmur-draw").as_ptr(),
            WS_POPUP,
            -32000,
            -32000,
            1,
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        )
    };
    if h.is_null() {
        return None;
    }
    // Не исключается из захвата — не показываем: рисунки попали бы в трансляцию второй раз.
    if unsafe { SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE) } == 0 || !is_excluded(h) {
        unsafe { DestroyWindow(h) };
        return None;
    }
    Some(h)
}

/// Картинка слоя в памяти GDI (BGRA, умноженные на альфу, строки сверху вниз).
struct Canvas {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    size: (u32, u32),
}

impl Canvas {
    fn new(size: (u32, u32)) -> Option<Canvas> {
        unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                return None;
            }
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.0 as i32,
                biHeight: -(size.1 as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };
            let mut bits = std::ptr::null_mut();
            let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if bmp.is_null() || bits.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bmp);
            Some(Canvas { dc, bmp, old, bits: bits.cast(), size })
        }
    }

    fn put(&mut self, pm: &Pixmap, a: Area) {
        debug_assert!(a.x + a.w <= self.size.0 && a.y + a.h <= self.size.1);
        let (row, stride) = (a.w as usize * 4, self.size.0 as usize * 4);
        for (i, src) in pm.data().chunks_exact(row).enumerate() {
            let at = (a.y as usize + i) * stride + a.x as usize * 4;
            // SAFETY: область внутри картинки (bounds обрезает по size), буфер — size.0 × size.1 × 4 байт.
            let dst = unsafe { std::slice::from_raw_parts_mut(self.bits.add(at), row) };
            for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                *d = [s[2], s[1], s[0], s[3]];
            }
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.dc);
        }
    }
}

#[derive(Default, Clone)]
struct Scene {
    target: Option<Target>,
    view: DrawView,
    colors: HashMap<String, [u8; 3]>,
}

/// Состояние окна в его потоке.
struct Layer {
    hwnd: HWND,
    canvas: Option<Canvas>,
    shown: Vec<Shown>,
    rect: Option<ScreenRect>,
    visible: bool,
    timer: usize,
}

impl Layer {
    fn hide(&mut self) {
        if self.visible {
            unsafe { ShowWindow(self.hwnd, SW_HIDE) };
            self.visible = false;
        }
    }

    /// `stop` — true, если рисунки уже убрали («Забрать», «Стереть»): кадр не показываем.
    fn frame(&mut self, scene: &Scene, now: Instant, stop: &dyn Fn() -> bool) {
        if scene.view.strokes.is_empty() || scene.target.is_none() {
            self.hide();
            self.canvas = None;
            self.shown.clear();
            if self.timer != 0 {
                unsafe { KillTimer(std::ptr::null_mut(), self.timer) };
                self.timer = 0;
            }
            return;
        }
        if self.timer == 0 {
            self.timer = unsafe { SetTimer(std::ptr::null_mut(), 0, FRAME_MS, None) };
        }
        // свёрнутое окно: слой скрыт, но следим — развернут, покажем снова
        let rect = scene.target.and_then(|t| inject::visible_rect(&t)).filter(|r| r.width > 0 && r.height > 0);
        let Some(rect) = rect else { return self.hide() };
        let size = (rect.width as u32, rect.height as u32);
        let fresh = self.canvas.as_ref().is_none_or(|c| c.size != size);
        if fresh {
            self.shown.clear();
            self.canvas = Canvas::new(size);
        }
        let Some(canvas) = &mut self.canvas else { return self.hide() };
        let new = shown(&scene.view, &scene.colors, now);
        let area = if fresh { Some(Area { x: 0, y: 0, w: size.0, h: size.1 }) } else { dirty(&self.shown, &new, size) };
        if let Some(a) = area {
            let Some(pm) = render(&scene.view, &scene.colors, size, a, now, stop) else {
                self.canvas = None; // следующий кадр — целиком
                return self.hide();
            };
            canvas.put(&pm, a);
            let at = POINT { x: rect.left, y: rect.top };
            let sz = SIZE { cx: rect.width, cy: rect.height };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let part = RECT { left: a.x as i32, top: a.y as i32, right: (a.x + a.w) as i32, bottom: (a.y + a.h) as i32 };
            let info = UPDATELAYEREDWINDOWINFO {
                cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
                hdcDst: std::ptr::null_mut(),
                pptDst: &at,
                psize: &sz,
                hdcSrc: canvas.dc,
                pptSrc: &src,
                crKey: 0,
                pblend: &blend,
                dwFlags: ULW_ALPHA,
                prcDirty: if fresh { std::ptr::null() } else { &part },
            };
            if unsafe { UpdateLayeredWindowIndirect(self.hwnd, &info) } == 0 {
                log::warn!("рисование: слой не обновился");
                self.canvas = None; // в следующий раз — целиком
                return self.hide();
            }
            self.shown = new;
        }
        if stop() || !is_excluded(self.hwnd) {
            return self.hide();
        }
        if !self.visible || self.rect != Some(rect) || area.is_some() {
            let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOSIZE;
            unsafe { SetWindowPos(self.hwnd, HWND_TOPMOST, rect.left, rect.top, 0, 0, flags) };
            self.visible = true;
            self.rect = Some(rect);
        }
    }
}

pub struct DrawOverlay {
    thread_id: u32,
    scene: Arc<Mutex<Scene>>,
    /// Растёт, когда рисунки убирают: отменяет кадр, который рисуется прямо сейчас.
    epoch: Arc<AtomicU64>,
    #[cfg(test)]
    hwnd: isize,
}

impl DrawOverlay {
    /// None — окно не исключается из захвата (старая Windows): рисование не предлагаем.
    pub fn new() -> Option<DrawOverlay> {
        let scene: Arc<Mutex<Scene>> = Arc::default();
        let theirs = scene.clone();
        let epoch = Arc::new(AtomicU64::new(0));
        let current = epoch.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("rc-draw".into())
            .spawn(move || {
                let hwnd = create_window();
                let _ = tx.send((unsafe { GetCurrentThreadId() }, hwnd.map(|h| h as isize)));
                let Some(hwnd) = hwnd else { return };
                let mut layer = Layer { hwnd, canvas: None, shown: Vec::new(), rect: None, visible: false, timer: 0 };
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                let mut last = None::<Instant>;
                while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
                    if msg.hwnd.is_null() && matches!(msg.message, WM_SYNC | WM_TIMER) {
                        // номер читаем под тем же замком, под которым его меняет show
                        let (s, seen) = {
                            let s = theirs.lock().unwrap();
                            (s.clone(), current.load(Ordering::SeqCst))
                        };
                        // между кадрами ждём таймера; «убрать всё» — сразу
                        let soon = last.is_some_and(|t| t.elapsed().as_millis() < (FRAME_MS - 3) as u128);
                        if msg.message == WM_TIMER || layer.timer == 0 || !soon || s.view.strokes.is_empty() {
                            let now = Instant::now();
                            layer.frame(&s, now, &|| current.load(Ordering::SeqCst) != seen);
                            last = Some(now);
                        }
                        continue;
                    }
                    unsafe {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                layer.frame(&Scene::default(), Instant::now(), &|| false);
                unsafe { DestroyWindow(hwnd) };
            })
            .ok()?;
        let (thread_id, hwnd) = rx.recv().ok()?;
        let Some(_hwnd) = hwnd else {
            log::warn!("рисование: слой нельзя исключить из захвата — рисование недоступно");
            return None;
        };
        Some(DrawOverlay {
            thread_id,
            scene,
            epoch,
            #[cfg(test)]
            hwnd: _hwnd,
        })
    }
}

impl DrawSurface for DrawOverlay {
    fn show(&self, target: Option<Target>, view: DrawView, colors: HashMap<String, [u8; 3]>) {
        {
            let mut s = self.scene.lock().unwrap();
            if s.target == target && s.view == view && s.colors == colors {
                return;
            }
            if target.is_none() || view.strokes.is_empty() {
                self.epoch.fetch_add(1, Ordering::SeqCst);
            }
            *s = Scene { target, view, colors };
        }
        unsafe { PostThreadMessageW(self.thread_id, WM_SYNC, 0, 0) };
    }
}

impl Drop for DrawOverlay {
    fn drop(&mut self) {
        unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::draw::Board;
    use crate::remote::proto::{DrawOp, quant};
    use std::time::Duration;

    const RED: [u8; 3] = [250, 10, 20];

    fn colors() -> HashMap<String, [u8; 3]> {
        HashMap::from([("a".to_string(), RED)])
    }
    /// Линия через точки (доли картинки), закончена в `t0`.
    fn view(pts: &[(f32, f32)], keep: bool, t0: Instant) -> DrawView {
        let mut b = Board::default();
        b.apply("a", &DrawOp::Start { id: 1, keep, p: quant(pts[0].0, pts[0].1) }, t0);
        if pts.len() > 1 {
            b.apply("a", &DrawOp::Points { id: 1, p: pts[1..].iter().map(|p| quant(p.0, p.1)).collect() }, t0);
        }
        b.apply("a", &DrawOp::End { id: 1 }, t0);
        b.view()
    }
    fn full(w: u32, h: u32) -> Area {
        Area { x: 0, y: 0, w, h }
    }
    fn px(p: &Pixmap, x: u32, y: u32) -> [u8; 4] {
        let c = p.pixel(x, y).unwrap();
        [c.red(), c.green(), c.blue(), c.alpha()]
    }

    #[test]
    fn line_width_rule() {
        assert_eq!(line_width(1080.0), 4.0);
        assert_eq!(line_width(300.0), 2.0);
        assert_eq!(line_width(2160.0), 8.0);
    }

    #[test]
    fn render_is_transparent_outside_line() {
        let t0 = Instant::now();
        let v = view(&[(0.1, 0.5), (0.9, 0.5)], false, t0);
        let p = render(&v, &colors(), (400, 300), full(400, 300), t0, &|| false).unwrap();
        assert_eq!(px(&p, 200, 150), [RED[0], RED[1], RED[2], 255]);
        assert_eq!(px(&p, 200, 100)[3], 0);
        assert_eq!(px(&p, 5, 150)[3], 0);
        // вся линия с обводкой — внутри bounds
        let b = bounds(&v.strokes[0].1, 0, (400, 300));
        for y in 0..300 {
            for x in 0..400 {
                let inside = x >= b.x && x < b.x + b.w && y >= b.y && y < b.y + b.h;
                assert!(inside || px(&p, x, y)[3] == 0, "{x},{y} вне {b:?}");
            }
        }
    }

    #[test]
    fn partial_render_equals_full() {
        let t0 = Instant::now();
        let v = view(&[(0.1, 0.1), (0.5, 0.8), (0.9, 0.2)], false, t0);
        let all = render(&v, &colors(), (400, 300), full(400, 300), t0, &|| false).unwrap();
        let a = Area { x: 150, y: 120, w: 120, h: 130 };
        let part = render(&v, &colors(), (400, 300), a, t0, &|| false).unwrap();
        let diff = |dx: u32| {
            let (mut max, mut many) = (0u8, 0);
            for y in 0..a.h {
                for x in 0..a.w {
                    let (p, q) = (px(&part, x, y), px(&all, a.x + x + dx, a.y + y));
                    let d = (0..4).map(|i| p[i].abs_diff(q[i])).max().unwrap();
                    max = max.max(d);
                    many += (d > 3) as u32;
                }
            }
            (max, many)
        };
        // tiny-skia по-разному округляет сглаженный край у границы области: единичные пиксели, на глаз не видно
        let (max, many) = diff(0);
        assert!(max <= 24 && many <= 20, "{max} {many}");
        assert!(diff(1).1 > 500, "сдвиг на пиксель тест бы заметил");
    }

    #[test]
    fn dot_is_visible() {
        let t0 = Instant::now();
        for pts in [&[(0.5, 0.5)][..], &[(0.5, 0.5), (0.5, 0.5)][..]] {
            let p = render(&view(pts, false, t0), &colors(), (401, 301), full(401, 301), t0, &|| false).unwrap();
            assert_eq!(px(&p, 200, 150)[3], 255);
        }
    }

    #[test]
    fn faded_is_empty() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(6);
        let pts = [(0.1, 0.5), (0.9, 0.5)];
        let p = render(&view(&pts, false, t0), &colors(), (100, 100), full(100, 100), later, &|| false).unwrap();
        assert!(p.data().iter().all(|b| *b == 0));
        let p = render(&view(&pts, true, t0), &colors(), (100, 100), full(100, 100), later, &|| false).unwrap();
        assert_eq!(px(&p, 50, 50)[3], 255, "📌 не исчезает");
    }

    #[test]
    fn render_can_be_cancelled() {
        let t0 = Instant::now();
        let v = view(&[(0.1, 0.5), (0.9, 0.5)], true, t0);
        assert!(render(&v, &colors(), (100, 100), full(100, 100), t0, &|| true).is_none());
    }

    /// «Забрать» во время долгого кадра: кадр отменяется и слой не показывается. Обычные линии кадр не отменяют.
    #[test]
    fn clearing_cancels_current_frame() {
        let t0 = Instant::now();
        let layer = DrawOverlay::new().expect("слой");
        let epoch = || layer.epoch.load(std::sync::atomic::Ordering::SeqCst);
        let before = epoch();
        // цели нет в системе: окно остаётся скрытым
        layer.show(Some(Target::Window(0x7fff_fff0)), view(&[(0.1, 0.1)], true, t0), colors());
        assert_eq!(epoch(), before);
        layer.show(None, DrawView::default(), HashMap::new());
        assert_eq!(epoch(), before + 1);
    }

    /// Замер (вручную, release): предел одного рисующего на экране 4K, полная перерисовка.
    #[test]
    #[ignore]
    fn bench_4k_author_limit() {
        let t0 = Instant::now();
        let mut b = Board::default();
        let mut now = t0;
        for id in 0..10u32 {
            b.apply("a", &DrawOp::Start { id, keep: true, p: (0, 0) }, now);
            for k in 0..41u32 {
                now += Duration::from_millis(25);
                let zig = |i: u32| ((((k * 48 + i) * 37 + id * 900) % 65536) as u16, if i.is_multiple_of(2) { 2000 } else { 63000 });
                b.apply("a", &DrawOp::Points { id, p: (0..48).map(zig).collect() }, now);
            }
        }
        let v = b.view();
        let points: usize = v.strokes.iter().map(|(_, s)| s.pts.len()).sum();
        let at = Instant::now();
        render(&v, &colors(), (3840, 2160), full(3840, 2160), now, &|| false).unwrap();
        eprintln!("ЗАМЕР 4K: точек {points}, кадр {:?}", at.elapsed());
    }

    /// Перерисовывается только новое: продолжение линии — не вся линия, стёртая — вся её область, без изменений — ничего.
    #[test]
    fn dirty_covers_only_changes() {
        let t0 = Instant::now();
        let size = (1000, 1000);
        let mut b = Board::default();
        b.apply("a", &DrawOp::Start { id: 1, keep: true, p: quant(0.1, 0.1) }, t0);
        b.apply("a", &DrawOp::Points { id: 1, p: vec![quant(0.5, 0.1)] }, t0);
        let one = shown(&b.view(), &colors(), t0);
        assert_eq!(dirty(&one, &one, size), None);
        b.apply("a", &DrawOp::Points { id: 1, p: vec![quant(0.5, 0.9)] }, t0);
        let two = shown(&b.view(), &colors(), t0);
        let d = dirty(&one, &two, size).unwrap();
        assert!(d.x > 400 && d.y < 110 && d.y + d.h > 890, "{d:?}");
        let gone = dirty(&two, &[], size).unwrap();
        assert!(gone.x < 110 && gone.x + gone.w > 490 && gone.h > 780, "{gone:?}");
    }

    /// Слой закрывает окно целиком, но для мыши (и проверки цели клика) его нет, фокус не трогает, в захват не попадает.
    #[test]
    fn overlay_is_invisible_to_hit_test() {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GW_HWNDNEXT, GWL_EXSTYLE, GetForegroundWindow, GetWindow, GetWindowLongPtrW, GetWindowRect, IsWindowVisible,
            SW_SHOWNOACTIVATE, WindowFromPoint,
        };
        let Some(m) = second_monitor() else {
            eprintln!("ПРОПУЩЕНО: второго монитора нет — проверить вживую, что клики проходят сквозь рисунки");
            return;
        };
        let base = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                wide("BUTTON").as_ptr(),
                wide("draw-test").as_ptr(),
                WS_POPUP,
                m.left + 120,
                m.top + 120,
                300,
                200,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!base.is_null());
        unsafe { ShowWindow(base, SW_SHOWNOACTIVATE) };
        let layer = DrawOverlay::new().expect("слой");
        let hwnd = layer.hwnd as HWND;
        let t0 = Instant::now();
        layer.show(Some(Target::Window(base as isize)), view(&[(0.0, 0.5), (1.0, 0.5)], true, t0), colors());
        std::thread::sleep(Duration::from_millis(400));
        let r = inject::target_rect(&Target::Window(base as isize)).unwrap();
        let mid = POINT { x: r.left + r.width / 2, y: r.top + r.height / 2 };
        let (hit, fg, visible, style) = unsafe {
            (WindowFromPoint(mid), GetForegroundWindow(), IsWindowVisible(hwnd) != 0, GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32)
        };
        let mut lr: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetWindowRect(hwnd, &mut lr) };
        // слой действительно над подложкой — иначе проверка ничего не значит
        let mut above = false;
        let mut w = hwnd;
        for _ in 0..2000 {
            w = unsafe { GetWindow(w, GW_HWNDNEXT) };
            if w.is_null() || w == base {
                above = w == base;
                break;
            }
        }
        let excluded = is_excluded(hwnd);
        layer.show(None, DrawView::default(), HashMap::new());
        std::thread::sleep(Duration::from_millis(150));
        let hidden = unsafe { IsWindowVisible(hwnd) } == 0;
        unsafe { DestroyWindow(base) };
        assert!(visible && above, "слой виден ({visible}) и выше подложки ({above})");
        assert_eq!((lr.left, lr.top, lr.right - lr.left, lr.bottom - lr.top), (r.left, r.top, r.width, r.height));
        assert!(hit == base, "клик должен попасть в окно под слоем");
        assert!(fg != hwnd && fg != base, "фокус не тронут");
        assert!(style & WS_EX_TRANSPARENT != 0, "захват не считает окно закрытым слоем");
        assert!(excluded, "после показа слой всё ещё исключён из захвата");
        assert!(hidden, "без линий слой скрыт");
    }

    fn second_monitor() -> Option<crate::remote::geom::ScreenRect> {
        use windows_sys::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
        unsafe extern "system" fn add(m: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> windows_sys::core::BOOL {
            unsafe { (*(out as *mut Vec<isize>)).push(m as isize) };
            1
        }
        let mut all: Vec<isize> = Vec::new();
        unsafe { EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(add), &raw mut all as LPARAM) };
        // у основного монитора левый верхний угол всегда (0, 0)
        all.into_iter().filter_map(|m| inject::target_rect(&Target::Monitor(m))).find(|r| (r.left, r.top) != (0, 0))
    }
}

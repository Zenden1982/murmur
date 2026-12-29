//! Просмотр трансляций (фаза 6): входящее видео → RGBA (libyuv) в фоне → текстура egui.
//!
//! На каждую просматриваемую трансляцию — своя tokio-задача: `NativeVideoStream` с очередью в один кадр
//! (только последний, без накопления задержки), конвертация I420 → RGBA прямо в пиксели `ColorImage`,
//! UI забирает последний кадр каждого потока и обновляет текстуру только при отрисовке.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, ColorImage, TextureHandle, TextureId, TextureOptions};
use futures_util::StreamExt;
use livekit::prelude::RemoteVideoTrack;
use livekit::webrtc::video_frame::native::VideoFrameBufferExt;
use livekit::webrtc::video_frame::{VideoBuffer, VideoFormatType};
use livekit::webrtc::video_stream::native::NativeVideoStream;

/// Кадр трансляции для отрисовки.
#[derive(Clone, Copy)]
pub struct Frame {
    pub texture: TextureId,
    /// Размер видео в пикселях.
    pub size: [usize; 2],
    pub fps: f32,
    /// Давно нет новых кадров (стример свернул окно, сеть): показать подсказку.
    pub stale: bool,
}

struct Slot {
    receiver: Option<Arc<()>>,
    texture: Option<TextureHandle>,
    pending: Option<ColorImage>,
    size: [usize; 2],
    fps: f32,
    last: Instant,
}

impl Slot {
    fn empty() -> Self {
        Self { receiver: None, texture: None, pending: None, size: [0, 0], fps: 0.0, last: Instant::now() }
    }
}

/// Общий склад текстур трансляций: пишут задачи приёма, читает UI.
#[derive(Clone)]
pub struct VideoHub {
    ctx: egui::Context,
    slots: Arc<Mutex<HashMap<String, Slot>>>,
}

impl VideoHub {
    pub fn new(ctx: &egui::Context) -> Self {
        Self { ctx: ctx.clone(), slots: Default::default() }
    }

    pub fn frame(&self, identity: &str) -> Option<Frame> {
        let mut slots = self.slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let s = slots.get_mut(identity)?;
        if let Some(image) = s.pending.take() {
            let size = image.size;
            match &mut s.texture {
                Some(tex) if s.size == size => tex.set_partial([0, 0], image, TextureOptions::LINEAR),
                Some(tex) => tex.set(image, TextureOptions::LINEAR),
                None => {
                    s.texture = Some(self.ctx.load_texture(format!("stream-{identity}"), image, TextureOptions::LINEAR));
                    #[cfg(feature = "diag")]
                    crate::diag_mem::on_texture();
                }
            }
            s.size = size;
        }
        Some(Frame { texture: s.texture.as_ref()?.id(), size: s.size, fps: s.fps, stale: s.last.elapsed() > Duration::from_secs(3) })
    }

    pub fn remove(&self, identity: &str) {
        self.slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(identity);
    }

    pub fn clear(&self) {
        self.slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }

    // Регистрируем до spawn: задача может стартовать уже после remove/clear.
    // При смене слоя оставляем последнюю текстуру, пока новый приёмник не выдаст кадр.
    fn register_receiver(&self, identity: &str) -> Arc<()> {
        let receiver = Arc::new(());
        let mut slots = self.slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.entry(identity.to_owned()).or_insert_with(Slot::empty).receiver = Some(receiver.clone());
        receiver
    }

    fn put(&self, identity: &str, image: ColorImage, fps: f32) {
        self.put_frame(identity, None, image, fps);
    }

    /// При сворачивании eframe может вызывать только logic. Пока UI не забрал кадр,
    /// заменяем его здесь: set_partial в потоке приёма копил бы все кадры в egui.
    fn put_frame(&self, identity: &str, receiver: Option<&Arc<()>>, image: ColorImage, fps: f32) {
        let mut slots = self.slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // abort не прерывает block_in_place. Проверка и запись атомарны относительно
        // remove, clear и замены приёмника с тем же identity.
        let s = match (slots.get_mut(identity), receiver) {
            (Some(s), Some(id)) if s.receiver.as_ref().is_some_and(|current| Arc::ptr_eq(current, id)) => s,
            (_, Some(_)) => return,
            (Some(s), None) => s,
            (None, None) => slots.entry(identity.to_owned()).or_insert_with(Slot::empty),
        };
        #[cfg(feature = "diag")]
        crate::diag_mem::on_put((image.size[0] * image.size[1] * 4) as u64);
        s.pending = Some(image);
        s.fps = fps;
        s.last = Instant::now();
        drop(slots);
        self.ctx.request_repaint();
    }

    #[cfg(feature = "diag")]
    pub fn diag_slots(&self) -> (usize, usize, usize, usize) {
        let slots = self.slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let textures = slots.values().map(|s| s.size[0] * s.size[1] * 4).sum();
        let pending = slots.values().filter_map(|s| s.pending.as_ref());
        (slots.len(), textures, pending.clone().count(), pending.map(|img| img.size[0] * img.size[1] * 4).sum())
    }

    /// Кладёт локальный кадр (превью своей камеры).
    pub fn put_i420(&self, key: &str, frame: &capture_win::I420Buffer) {
        if let Some(image) = to_image(frame) {
            self.put(key, image, 0.0);
        }
    }

    /// Задача приёма кадров одной трансляции (остановка — `abort()` хэндла).
    pub fn spawn_receiver(&self, identity: String, track: RemoteVideoTrack) -> tokio::task::JoinHandle<()> {
        let receiver = self.register_receiver(&identity);
        let hub = self.clone();
        tokio::spawn(async move {
            // Очередь по умолчанию — один кадр: если UI/конвертация не успевают, старый кадр заменяется новым.
            let mut stream = NativeVideoStream::new(track.rtc_track());
            let mut fps = Fps::default();
            let mut warned = false;
            let mut last_at: Option<Instant> = None;
            while let Some(frame) = stream.next().await {
                if capture_win::diag::on() {
                    let now = Instant::now();
                    if let Some(t) = last_at
                        && now.duration_since(t) >= Duration::from_millis(400)
                    {
                        log::info!("ДИАГ зритель {identity}: кадров не было {} мс", now.duration_since(t).as_millis());
                    }
                    last_at = Some(now);
                }
                let image = tokio::task::block_in_place(|| to_image(frame.buffer.as_ref()));
                match image {
                    Some(image) => hub.put_frame(&identity, Some(&receiver), image, fps.tick()),
                    None if !warned => {
                        warned = true;
                        log::warn!("трансляция {identity}: неподдерживаемый буфер {:?}", frame.buffer.buffer_type());
                    }
                    None => {}
                }
            }
            log::info!("трансляция {identity}: поток видео закончился");
        })
    }

    /// Отладка вёрстки (MURMUR_DEMO): синтетическая «картинка трансляции».
    #[cfg(debug_assertions)]
    pub fn put_demo(&self, identity: &str, t: f32) {
        // MURMUR_DEMO_SIZE=640x348 — другой размер кадра (проверка полей при несовпадении пропорций).
        let (w, h) = std::env::var("MURMUR_DEMO_SIZE")
            .ok()
            .and_then(|s| s.split_once('x').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?))))
            .unwrap_or((640usize, 360usize));
        let mut px = vec![Color32::BLACK; w * h];
        for y in 0..h {
            for x in 0..w {
                let fx = x as f32 / w as f32;
                let fy = y as f32 / h as f32;
                let r = (40.0 + 120.0 * fx) as u8;
                let g = (30.0 + 60.0 * (fy + 0.2 * (t + fx * 6.0).sin()).clamp(0.0, 1.0)) as u8;
                let b = (60.0 + 140.0 * (1.0 - fy)) as u8;
                px[y * w + x] = Color32::from_rgb(r, g, b);
            }
        }
        self.put(identity, ColorImage::new([w, h], px), 30.0);
    }
}

/// I420 → RGBA (порядок байт R,G,B,A = libyuv «ABGR»), сразу в пиксели egui (`Color32` непрозрачный = RGBA).
fn to_image(buffer: &dyn VideoBuffer) -> Option<ColorImage> {
    let i420 = buffer.as_i420()?;
    let (w, h) = (i420.width() as usize, i420.height() as usize);
    if w == 0 || h == 0 {
        return None;
    }
    // calloc: без поэлементного заполнения (кадр всё равно целиком перезаписывается).
    let mut pixels: Vec<Color32> = bytemuck::zeroed_vec(w * h);
    let dst: &mut [u8] = bytemuck::cast_slice_mut(&mut pixels);
    i420.to_argb(VideoFormatType::ABGR, dst, (w * 4) as u32, w as i32, h as i32);
    Some(ColorImage::new([w, h], pixels))
}

/// Скользящая оценка к/с по интервалам между кадрами.
#[derive(Default)]
struct Fps {
    window_start: Option<Instant>,
    n: u32,
    value: f32,
}

impl Fps {
    fn tick(&mut self) -> f32 {
        let now = Instant::now();
        let start = *self.window_start.get_or_insert(now);
        self.n += 1;
        let dt = now.duration_since(start).as_secs_f32();
        if dt >= 1.0 {
            self.value = self.n as f32 / dt;
            self.n = 0;
            self.window_start = Some(now);
        }
        self.value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "diag")]
    #[test]
    #[ignore = "ручной замер памяти процесса, запускать отдельно"]
    fn minimized_video_memory() {
        let ctx = egui::Context::default();
        let hub = VideoHub::new(&ctx);
        let img = || ColorImage::new([1920, 1080], vec![Color32::BLACK; 1920 * 1080]);
        hub.put("test", img(), 0.0);
        let id = hub.frame("test").unwrap().texture;
        ctx.run_ui(Default::default(), |_| {}).textures_delta.clear();
        let before = crate::diag_mem::private_mb();
        for _ in 0..15 {
            hub.put("test", img(), 0.0);
            let _ = ctx.run_logic(&Default::default(), |_| {});
        }
        let peak = crate::diag_mem::private_mb();
        let mut out = ctx.run_ui(Default::default(), |_| {
            hub.frame("test");
        });
        let count = out.textures_delta.set.get(&id).map_or(0, |v| v.len());
        out.textures_delta.clear();
        eprintln!("private MiB: {before} -> {peak}, uploads: {count}");
        assert_eq!(count, 1);
    }
    use livekit::webrtc::video_frame::I420Buffer;

    #[test]
    fn i420_to_rgba_colors() {
        // Чистый белый и «чёрный» в BT.601 limited: Y=235/16, U=V=128.
        let mut buf = I420Buffer::new(4, 2);
        {
            let (y, u, v) = buf.data_mut();
            y.fill(235);
            y[0] = 16;
            u.fill(128);
            v.fill(128);
        }
        let img = to_image(&buf).expect("i420");
        assert_eq!(img.size, [4, 2]);
        let p = img.pixels[1];
        assert!(p.r() > 245 && p.g() > 245 && p.b() > 245 && p.a() == 255, "{p:?}");
        let k = img.pixels[0];
        assert!(k.r() < 10 && k.g() < 10 && k.b() < 10 && k.a() == 255, "{k:?}");
    }

    #[test]
    fn i420_red_is_red() {
        // Красный BT.601 limited: Y=81, U=90, V=240 → порядок каналов не перепутан (R, а не B).
        let mut buf = I420Buffer::new(2, 2);
        {
            let (y, u, v) = buf.data_mut();
            y.fill(81);
            u.fill(90);
            v.fill(240);
        }
        let p = to_image(&buf).unwrap().pixels[0];
        assert!(p.r() > 200 && p.b() < 60, "{p:?}");
    }

    #[test]
    fn poisoned_slots_do_not_panic() {
        // Паника в другом потоке отравляет мьютекс — чтение кадра не должно паниковать.
        let hub = VideoHub::new(&egui::Context::default());
        let slots = hub.slots.clone();
        let _ = std::thread::spawn(move || {
            let _guard = slots.lock().unwrap();
            panic!("poison slots");
        })
        .join();
        assert!(hub.frame("neo").is_none());
        hub.remove("neo");
        hub.clear();
    }

    #[test]
    fn put_from_thread_keeps_latest_until_run_ui() {
        let ctx = egui::Context::default();
        let hub = VideoHub::new(&ctx);
        let img = || ColorImage::new([8, 6], vec![Color32::BLACK; 8 * 6]);
        hub.put("neo", img(), 0.0);
        let tex_id = hub.frame("neo").expect("слот создан").texture;
        ctx.run_ui(egui::RawInput::default(), |_| {}).textures_delta.clear(); // начальный проход

        // Дальше кадры кладёт отдельный поток; между кадрами — только run_logic («окно свёрнуто»).
        // Синхронизация — каналы, без sleep: кадр строго до своего run_logic, run_logic — до следующего кадра.
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (put_tx, put_rx) = std::sync::mpsc::channel::<()>();
        let feeder = {
            let hub = hub.clone();
            std::thread::spawn(move || {
                let mut n = 0u32;
                while go_rx.recv().is_ok() {
                    let mut image = img();
                    image.pixels[0] = Color32::from_gray(n as u8);
                    hub.put("neo", image, n as f32);
                    n += 1;
                    let _ = put_tx.send(());
                }
                n
            })
        };
        for _ in 0..10 {
            go_tx.send(()).expect("поток подачи жив");
            put_rx.recv().expect("кадр положен");
            let _ = ctx.run_logic(&egui::RawInput::default(), |_| {});
        }
        drop(go_tx);
        assert_eq!(feeder.join().expect("поток подачи"), 10);

        // До возобновления отрисовки нет обновлений egui, в слоте только последний кадр.
        let mut delta = ctx.tex_manager().write().take_delta();
        let queued = delta.set.contains_key(&tex_id);
        delta.clear();
        assert!(!queued);
        assert_eq!(hub.slots.lock().unwrap()["neo"].pending.as_ref().unwrap().pixels[0], Color32::from_gray(9));
        let mut out = ctx.run_ui(Default::default(), |_| {
            assert_eq!(hub.frame("neo").unwrap().fps, 9.0);
            assert_eq!(hub.frame("neo").unwrap().texture, tex_id);
        });
        let count = out.textures_delta.set.get(&tex_id).map_or(0, |v| v.len());
        out.textures_delta.clear();
        assert_eq!(count, 1);
        // Повтора нет: второй проход эту текстуру уже не трогает.
        let mut out = ctx.run_ui(egui::RawInput::default(), |_| {});
        assert_eq!(out.textures_delta.set.get(&tex_id).map_or(0, |v| v.len()), 0);
        out.textures_delta.clear();
    }

    #[test]
    fn pending_frames_are_per_stream_and_cleared_on_stop() {
        let ctx = egui::Context::default();
        let hub = VideoHub::new(&ctx);
        let img = |w| ColorImage::new([w, 6], vec![Color32::BLACK; w * 6]);
        hub.put("a", img(8), 1.0);
        let id = hub.frame("a").unwrap().texture;
        ctx.run_ui(Default::default(), |_| {}).textures_delta.clear();
        for w in 9..=18 {
            hub.put("a", img(w), 2.0);
            hub.put("b", img(6), 3.0);
        }
        hub.remove("b");
        assert!(hub.frame("b").is_none());
        let frame = hub.frame("a").unwrap();
        assert_eq!(frame.texture, id);
        assert_eq!(frame.size, [18, 6]);
        hub.put("a", img(12), 4.0);
        hub.clear();
        assert!(hub.frame("a").is_none());
        ctx.run_ui(Default::default(), |_| {}).textures_delta.clear();
    }

    #[test]
    fn pip_child_consumes_video_deltas_before_hidden_root() {
        let ctx = egui::Context::default();
        ctx.set_embed_viewports(false);
        let hub = VideoHub::new(&ctx);
        let id = egui::ViewportId::from_hash_of("pip-window");
        let img = || ColorImage::new([8, 6], vec![Color32::BLACK; 48]);
        hub.put("a", img(), 0.0);
        let texture = hub.frame("a").unwrap().texture;
        ctx.run_ui(Default::default(), |_| {}).drop_without_applying_deltas();
        // Как в render_immediate_viewport, без создания HWND и GPU.
        egui::Context::set_immediate_viewport_renderer(move |ctx, mut child| {
            assert_eq!(child.ids.this, id);
            assert_eq!(child.builder.active, Some(false));
            let mut input = egui::RawInput { viewport_id: id, ..Default::default() };
            input.viewports.insert(id, Default::default());
            let out = ctx.run_ui(input, |ui| (child.viewport_ui_cb)(ui));
            assert_eq!(out.textures_delta.set.get(&texture).map_or(0, |v| v.len()), 1);
            out.drop_without_applying_deltas();
        });
        for _ in 0..10 {
            let _ = ctx.run_logic(&Default::default(), |_| {});
            for _ in 0..3 {
                hub.put("a", img(), 1.0);
                hub.put("b", img(), 1.0);
                let out = ctx.run_ui(Default::default(), |_| {
                    assert_eq!(hub.frame("a").unwrap().texture, texture);
                    ctx.show_viewport_immediate(id, egui::ViewportBuilder::default().with_active(false), |_, _| {});
                });
                assert_eq!(out.viewport_output.len(), 2);
                assert!(!out.textures_delta.set.contains_key(&texture));
                out.drop_without_applying_deltas();
            }
            let out = ctx.run_ui(Default::default(), |_| {});
            assert_eq!(out.viewport_output.len(), 1);
            out.drop_without_applying_deltas();
        }
        assert!(hub.slots.lock().unwrap()["b"].texture.is_none());
    }

    #[test]
    fn late_receiver_frame_cannot_restore_or_overwrite_stream() {
        let hub = VideoHub::new(&egui::Context::default());
        let img = |w| ColorImage::new([w, 2], vec![Color32::BLACK; w * 2]);
        for clear_all in [false, true] {
            let old = hub.register_receiver("neo");
            let (resume, wait) = std::sync::mpsc::channel();
            let (done, ack) = std::sync::mpsc::channel();
            let worker = {
                let hub = hub.clone();
                std::thread::spawn(move || {
                    // Детерминированно проверяем оба момента завершения конвертации.
                    for _ in 0..2 {
                        let image = img(4);
                        wait.recv().unwrap();
                        hub.put_frame("neo", Some(&old), image, 1.0);
                        done.send(()).unwrap();
                    }
                })
            };
            if clear_all {
                hub.clear();
            } else {
                hub.remove("neo");
            }
            resume.send(()).unwrap();
            ack.recv().unwrap();
            assert!(hub.frame("neo").is_none());
            let current = hub.register_receiver("neo");
            hub.put_frame("neo", Some(&current), img(8), 2.0);
            resume.send(()).unwrap();
            worker.join().unwrap();
            let frame = hub.frame("neo").unwrap();
            assert_eq!(frame.size, [8, 2]);
            assert_eq!(frame.fps, 2.0);

            // Смена слоя без удаления слота тоже отзывает старый приёмник.
            let next = hub.register_receiver("neo");
            hub.put_frame("neo", Some(&current), img(4), 1.0);
            assert_eq!(hub.frame("neo").unwrap().size, [8, 2]);
            hub.put_frame("neo", Some(&next), img(6), 3.0);
            let switched = hub.frame("neo").unwrap();
            assert_eq!(switched.texture, frame.texture);
            assert_eq!(switched.size, [6, 2]);
        }
    }

    #[test]
    fn fps_estimate() {
        let mut f = Fps::default();
        let t0 = Instant::now();
        f.window_start = Some(t0 - Duration::from_millis(1000));
        f.n = 29;
        assert!((f.tick() - 30.0).abs() < 1.5);
    }
}

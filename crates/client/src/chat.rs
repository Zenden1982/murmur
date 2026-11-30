//! Текстовый чат (фаза 7, вариант A): история каналов с подгрузкой, новые сообщения в реальном времени (SSE),
//! картинки — Ctrl+V, перетаскивание, кнопка. Всё сетевое — в tokio, результаты — в UI через канал.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::Duration;

use chrono::{Datelike, Local, TimeZone};
use eframe::egui::{
    self, Align, Align2, Color32, ColorImage, CornerRadius, Frame, Id, Key, KeyboardShortcut, Margin, Modifiers, Rect,
    RichText, Sense, Stroke, StrokeKind, TextEdit, TextureHandle, TextureOptions, Ui, pos2, vec2,
};
use egui_phosphor::regular as ph;
use proto::{Attachment, Channel, Message, PublicUser, SendMessageRequest, ServerEvent, limits};

use crate::api::{Api, ApiError, ApiResult};
use crate::model::Model;
use crate::people::People;
use crate::kit;
use crate::theme as t;

/// Сообщения одного автора подряд в пределах этого времени — одной группой (без повторной шапки).
const GROUP_GAP_SECS: i64 = 5 * 60;
/// Картинки в ленте — не больше этого размера (логические точки).
const IMG_MAX: egui::Vec2 = egui::Vec2::new(420.0, 320.0);
/// Декодированная картинка в памяти — не больше этой стороны (пикселей).
const DECODE_MAX_SIDE: u32 = 2048;
/// Миниатюра вложения в поле ввода.
const THUMB: f32 = 88.0;
/// Подгружать старые сообщения, когда до верха осталось меньше.
const LOAD_OLDER_MARGIN: f32 = 400.0;
/// Запас вокруг видимой области ленты, внутри которого строки ещё рисуются (подгрузка картинок до появления на экране).
const CULL_MARGIN: f32 = 600.0;

/// Сколько сообщений держать в канале, историю которого загрузить нельзя.
const LIVE_MAX: usize = 500;
/// Пустая лента такого канала: заголовок и пояснение.
const LIVE_EMPTY: (&str, &str) = ("У вас нет права читать историю", "Новые сообщения появятся здесь");

/// Права в открытом канале.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChatRights {
    pub send: bool,
    /// Прикреплять свои файлы.
    pub attach: bool,
    /// Удалять чужие сообщения.
    pub manage: bool,
    /// Читать историю (без неё нельзя и ставить реакции).
    pub history: bool,
    /// Ставить эмодзи, которого под сообщением ещё нет.
    pub new_reactions: bool,
}

impl ChatRights {
    /// В ЛС можно всё, кроме удаления чужих сообщений.
    pub fn of(model: &Model, ch: &Channel) -> Self {
        use proto::perm;
        if crate::dms::is_dm(ch) {
            return Self { send: true, attach: true, manage: false, history: true, new_reactions: true };
        }
        let can = |p| model.can_in(ch, p);
        Self {
            send: can(perm::SEND_MESSAGES),
            attach: can(perm::ATTACH_FILES),
            manage: can(perm::MANAGE_MESSAGES),
            history: can(perm::READ_HISTORY),
            new_reactions: can(perm::ADD_REACTIONS),
        }
    }

    /// Поставить реакцию: `exists` — такая под сообщением уже есть. Снять свою можно всегда.
    fn can_react(self, exists: bool) -> bool {
        self.history && (exists || self.new_reactions)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Latest,
    Older,
    After,
}

/// Вложение, подготовленное к отправке: картинка (байты + миниатюра) или файл любого формата (`thumb` = None).
struct Prepared {
    bytes: Vec<u8>,
    thumb: Option<ColorImage>,
    size: [usize; 2],
    name: String,
}

/// Картинка вложения и, если это анимированный GIF, его байты.
type LoadedImage = (ColorImage, Option<Arc<Vec<u8>>>);

/// `generation` — поколение канала (у `Attach` — черновика) при запросе: если оно уже другое, ответ не возвращает то,
/// что с тех пор убрали.
enum Ev {
    History { channel: i64, generation: u64, mode: Mode, res: ApiResult<Vec<Message>> },
    Sent { channel: i64, generation: u64, local: u64, res: ApiResult<Message> },
    Server(ServerEvent),
    Disconnected { reason: String, fatal: bool },
    /// Картинка вложения; для анимированного GIF — ещё и его байты (кадры декодируются по требованию).
    /// `req` — номер загрузки (см. `Img::Loading`).
    Image { id: i64, req: u64, res: Result<LoadedImage, String> },
    /// Кадры анимированного GIF в размере показа.
    Anim { key: String, res: Result<(Vec<ColorImage>, Vec<u32>), String> },
    Attach { channel: i64, generation: u64, res: Vec<Result<Prepared, String>> },
    Notice(String),
    /// Ответ на удаление сообщения.
    Deleted { channel: i64, mid: i64, res: ApiResult<()> },
}

pub struct PendingImage {
    local: u64,
    bytes: Arc<Vec<u8>>,
    size: [usize; 2],
    /// None — файл (не картинка): показывается карточкой, уходит как есть.
    thumb: Option<TextureHandle>,
    name: String,
}

enum OutState {
    Sending,
    Failed(String),
}

/// Сообщение, которое ещё не подтвердил сервер.
struct Outgoing {
    local: u64,
    content: String,
    sticker: Option<String>,
    images: Vec<PendingImage>,
    /// Гифка из поиска: скачивается нашим сервером (с Klipy) уже при отправке.
    gif: Option<String>,
    state: OutState,
}

#[derive(Default)]
struct Log {
    /// По возрастанию id.
    msgs: Vec<Message>,
    loaded: bool,
    loading: bool,
    loading_older: bool,
    reached_start: bool,
    error: Option<String>,
    outbox: Vec<Outgoing>,
    scroll_to_bottom: bool,
    /// Высота ленты до того, как сверху добавились старые сообщения (чтобы не прыгала прокрутка).
    prepended_from: Option<f32>,
    last_content_h: f32,
    /// Сколько кадров лента уже показана (в первых кадрах прокрутка ещё не встала вниз — старое не грузим).
    shown_frames: u32,
    /// Вложения удалённых сообщений: они ещё могут быть в памяти (и открыты на весь экран), пока канал не пропадёт.
    deleted_attachments: Vec<i64>,
    /// Высоты уже нарисованных сообщений: невидимые за экраном строки не рисуем, а пропускаем на эту высоту.
    heights: std::collections::HashMap<i64, RowHeight>,
}

/// Запомненная высота строки ленты и то, при чём она получена (ширина, группировка, содержимое).
#[derive(Clone, Copy, PartialEq)]
struct RowKey {
    width: i32,
    grouped: bool,
    new_day: bool,
    content: usize,
    edited: Option<i64>,
    reactions: usize,
    attachments: usize,
}

#[derive(Clone, Copy)]
struct RowHeight {
    key: RowKey,
    h: f32,
}

#[derive(Default)]
struct Draft {
    text: String,
    images: Vec<PendingImage>,
    error: Option<String>,
}

/// Сколько байт текстур вложений держим в памяти (RGBA).
const IMAGE_TEXTURE_BUDGET: usize = 128 * 1024 * 1024;

/// Кадры анимации вложения в одном размере показа.
enum ChatAnim {
    Loading,
    Ready { frames: Vec<TextureHandle>, delays: Vec<u32>, bytes: usize },
    Failed,
}

/// Сколько GIF в ленте играют одновременно, остальные — первый кадр.
const GIF_SLOTS: usize = 4;

/// Играть ли GIF `id`: из видимых в прошлом кадре (и его самого) места получают самые новые (бо́льший id),
/// иначе свежая гифка внизу ленты оставалась на первом кадре, пока выше были видны старые.
fn gif_slot_ok(prev_visible: &[i64], id: i64, slots: usize) -> bool {
    let newer = prev_visible.iter().filter(|&&v| v > id).count();
    newer < slots
}

enum Img {
    /// Номер загрузки: ответ прежней (картинку с тех пор убрали) не подходит.
    Loading(u64),
    Ready(TextureHandle),
    Failed(String),
}

pub struct Chat {
    rt: tokio::runtime::Handle,
    ctx: egui::Context,
    api: Api,
    tx: std_mpsc::Sender<Ev>,
    rx: std_mpsc::Receiver<Ev>,
    logs: HashMap<i64, Log>,
    drafts: HashMap<i64, Draft>,
    /// Каналы без права читать историю (`Model::live_only`).
    live_only: HashSet<i64>,
    /// Ранние сообщения по каналам: раскладки ещё не загружены, и неизвестно, какие каналы без истории (до `end_early`).
    early: Option<HashMap<i64, Vec<Message>>>,
    /// Поколение канала: растёт, когда из него убирают загруженные сообщения.
    generations: HashMap<i64, u64>,
    /// Поколение черновика: растёт, только когда канал пропал (доступ к истории черновик не затрагивает).
    draft_generations: HashMap<i64, u64>,
    /// Канал, чьё поле ввода было на экране последним: открытая панель стикеров, эмодзи или GIF — его.
    shown: Option<i64>,
    images: HashMap<i64, Img>,
    /// Номер последней загрузки картинки.
    image_req: u64,
    /// Бюджет текстур вложений (вытесняются давно не показанные; при показе загружаются заново).
    image_lru: crate::anim_img::Lru,
    stream: Option<tokio::task::JoinHandle<()>>,
    online: bool,
    stream_error: Option<String>,
    /// Сессия недействительна — поток не перезапускаем (приложение само выйдет на экран входа).
    unauthorized: bool,
    next_local: u64,
    /// Картинка, открытая на весь экран.
    lightbox: Option<i64>,
    /// Короткое сообщение внизу (скопировано / сохранено / ошибка).
    notice: Option<(String, f64)>,
    /// Ctrl+V был нажат на прошлом кадре (ловим фронт нажатия).
    paste_down: bool,
    /// Новые данные о людях из потока событий — забирает приложение (`take_users`).
    users_in: Vec<PublicUser>,
    /// Высота нижней панели с полем ввода, измеренная в прошлом кадре (панель egui сама не сжимается).
    composer_h: f32,
    /// Мой id (своя реакция подсвечена).
    me_id: i64,
    /// Открыт выбор реакции для сообщения.
    react_menu: Option<i64>,
    /// Права в открытом канале.
    rights: ChatRights,
    /// Цвета ников авторов на сервере (высшая роль с цветом); в ЛС — пусто.
    name_colors: HashMap<i64, Color32>,
    /// Канал сервера (не ЛС): ник без цветной роли рисуется нейтральным цветом, а не цветом аватара.
    in_server: bool,
    /// Меню по ПКМ на сообщении: (сообщение, где открыть).
    msg_menu: Option<(i64, egui::Pos2)>,
    /// Окно «Удалить сообщение?»: (канал, сообщение, начало текста).
    delete_confirm: Option<(i64, i64, String)>,
    /// В этом кадре ПКМ пришёлся на вложение (у него своё меню).
    att_secondary: bool,
    /// Открыт выбор стикера.
    sticker_menu: bool,
    /// Открыта панель эмодзи у поля ввода.
    emoji_menu: bool,
    emoji_picker: crate::emoji::picker::Picker,
    gif_menu: bool,
    gif_picker: crate::gif_picker::GifPicker,
    /// Байты анимированных GIF вложений (id вложения → файл).
    gifs: HashMap<i64, Arc<Vec<u8>>>,
    anims: HashMap<String, ChatAnim>,
    anim_lru: crate::anim_img::Lru,
    /// Играть GIF в ленте (настройка «Анимировать GIF»).
    play_gifs: bool,
    /// Видимые GIF ленты: (кадр, id вложений в этом кадре) и список прошлого кадра — места отдаются самым новым.
    gif_seen: (u64, Vec<i64>),
    gif_prev: Vec<i64>,
    /// Панель эмодзи для реакции: (сообщение, кнопка-якорь).
    react_picker: Option<(i64, Rect)>,
    /// Недавние эмодзи (сохраняет приложение в настройках).
    recent_emoji: Vec<String>,
    recent_changed: bool,
    /// Подсказка :кодов: — выбранная строка и скрытый по Esc запрос.
    suggest_sel: usize,
    suggest_hidden: Option<String>,
    /// Отладка: шаги MURMUR_CHAT_SCRIPT и время последнего шага.
    #[cfg(debug_assertions)]
    script: (std::collections::VecDeque<String>, f64),
    #[cfg(debug_assertions)]
    scroll_top: bool,
}

impl Chat {
    pub fn new(rt: tokio::runtime::Handle, ctx: egui::Context, api: Api) -> Self {
        let gif_picker = crate::gif_picker::GifPicker::new(rt.clone(), ctx.clone(), api.clone());
        let (tx, rx) = std_mpsc::channel();
        Self {
            rt,
            ctx,
            api,
            tx,
            rx,
            logs: HashMap::new(),
            drafts: HashMap::new(),
            live_only: HashSet::new(),
            early: Some(HashMap::new()),
            generations: HashMap::new(),
            draft_generations: HashMap::new(),
            shown: None,
            images: HashMap::new(),
            image_req: 0,
            image_lru: crate::anim_img::Lru::new(IMAGE_TEXTURE_BUDGET),
            stream: None,
            online: false,
            stream_error: None,
            unauthorized: false,
            next_local: 1,
            lightbox: None,
            notice: None,
            paste_down: false,
            users_in: Vec::new(),
            composer_h: 64.0,
            me_id: 0,
            react_menu: None,
            rights: ChatRights { send: true, attach: true, manage: false, history: true, new_reactions: true },
            name_colors: HashMap::new(),
            in_server: false,
            msg_menu: None,
            delete_confirm: None,
            att_secondary: false,
            sticker_menu: false,
            emoji_menu: false,
            emoji_picker: Default::default(),
            gif_menu: false,
            gif_picker,
            gifs: HashMap::new(),
            anims: HashMap::new(),
            anim_lru: crate::anim_img::Lru::new(crate::anim_img::BUDGET_BYTES / 2),
            play_gifs: true,
            gif_seen: (0, Vec::new()),
            gif_prev: Vec::new(),
            react_picker: None,
            recent_emoji: Vec::new(),
            recent_changed: false,
            suggest_sel: 0,
            suggest_hidden: None,
            #[cfg(debug_assertions)]
            script: (
                std::env::var("MURMUR_CHAT_SCRIPT").map(|s| s.split('|').map(str::to_string).collect()).unwrap_or_default(),
                0.0,
            ),
            #[cfg(debug_assertions)]
            scroll_top: false,
        }
    }

    /// Отладка без мыши и клавиатуры (debug): MURMUR_CHAT_SCRIPT="wait|send:текст|paste|top|lightbox|close|send"
    /// — по шагу раз в 2 с: отправить, вставить из буфера, прокрутить ленту к началу, открыть/закрыть последнюю картинку.
    #[cfg(debug_assertions)]
    fn debug_script(&mut self, ui: &Ui, channel: i64) {
        let now = ui.input(|i| i.time);
        if self.script.0.is_empty() {
            return;
        }
        ui.ctx().request_repaint_after(Duration::from_millis(200));
        if now - self.script.1 < 2.0 {
            return;
        }
        self.script.1 = now;
        let step = self.script.0.pop_front().unwrap_or_default();
        log::info!("MURMUR_CHAT_SCRIPT: {step}");
        match step.split_once(':').unwrap_or((step.as_str(), "")) {
            ("send", text) => {
                if !text.is_empty() {
                    self.drafts.entry(channel).or_default().text = text.to_string();
                }
                self.send(channel);
            }
            ("type", text) => {
                self.drafts.entry(channel).or_default().text = text.to_string();
                // курсор в конец и фокус в поле — как будто напечатали
                let id = Id::new(("composer", channel));
                let mut st = egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
                st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(text.chars().count()))));
                st.store(ui.ctx(), id);
                ui.memory_mut(|m| m.request_focus(id));
            }
            ("enter", _) => ui.ctx().input_mut(|i| {
                i.events.push(egui::Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE })
            }),
            ("paste", _) => self.paste_from_clipboard(channel),
            ("pick", _) => self.pick_files(channel),
            ("attach", path) => self.attach_files(channel, vec![PathBuf::from(path)]),
            ("top", _) => self.scroll_top = true,
            ("lightbox", _) => {
                self.lightbox = self.logs.get(&channel).and_then(|l| l.msgs.iter().rev().find_map(|m| m.attachments.last().map(|a| a.id)))
            }
            ("close", _) => self.lightbox = None,
            // меню по ПКМ и окно удаления для последнего сообщения
            ("msgmenu", _) => {
                let last = self.logs.get(&channel).and_then(|l| l.msgs.iter().map(|m| m.id).max());
                self.msg_menu = last.map(|id| (id, ui.max_rect().center()));
            }
            ("confirm", _) => {
                let last = self.logs.get(&channel).and_then(|l| l.msgs.iter().max_by_key(|m| m.id));
                self.delete_confirm = last.map(|m| (channel, m.id, delete_preview(m)));
            }
            _ => {}
        }
    }

    /// Новый сервер/сессия: всё забываем, старые задачи пишут в закрытый канал.
    /// Отладка (MURMUR_DEMO): готовая лента без сервера.
    #[cfg(debug_assertions)]
    pub fn demo_seed(&mut self, channel: i64, msgs: Vec<Message>) {
        let log = self.logs.entry(channel).or_default();
        log.msgs = msgs;
        log.loaded = true;
        log.reached_start = true;
        log.scroll_to_bottom = true;
    }

    pub fn set_api(&mut self, api: Api) {
        self.gif_picker.set_api(api.clone());
        self.api = api;
        self.reset();
    }

    pub fn reset(&mut self) {
        if let Some(h) = self.stream.take() {
            h.abort();
        }
        let (tx, rx) = std_mpsc::channel();
        self.tx = tx;
        self.rx = rx;
        self.logs.clear();
        self.drafts.clear();
        self.live_only.clear();
        self.early = Some(HashMap::new());
        self.generations.clear();
        self.draft_generations.clear();
        self.shown = None;
        self.images.clear();
        self.image_lru.clear();
        self.gifs.clear();
        self.anims.clear();
        self.anim_lru.clear();
        self.gif_menu = false;
        self.online = false;
        self.stream_error = None;
        self.unauthorized = false;
        self.lightbox = None;
        self.msg_menu = None;
        self.delete_confirm = None;
        self.react_menu = None;
        self.react_picker = None;
        self.notice = None;
    }

    /// Поток событий: запустить, если ещё не идёт (вызывается каждый кадр главного экрана).
    pub fn ensure_stream(&mut self) {
        if self.stream.is_some() || self.unauthorized || !self.api.has_token() {
            return;
        }
        let (api, tx, ctx) = (self.api.clone(), self.tx.clone(), self.ctx.clone());
        self.stream = Some(self.rt.spawn(run_stream(api, tx, ctx)));
    }

    /// Сессия истекла (поток получил 401) — пусть приложение выйдет на экран входа.
    pub fn unauthorized(&self) -> bool {
        self.unauthorized
    }

    /// Имена/аватары, пришедшие в потоке событий с прошлого вызова.
    pub fn take_users(&mut self) -> Vec<PublicUser> {
        std::mem::take(&mut self.users_in)
    }

    pub fn lightbox_open(&self) -> bool {
        self.lightbox.is_some()
    }

    fn spawn<T: Send + 'static>(
        &self,
        fut: impl std::future::Future<Output = T> + Send + 'static,
        wrap: impl FnOnce(T) -> Ev + Send + 'static,
    ) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let r = fut.await;
            let _ = tx.send(wrap(r));
            ctx.request_repaint();
        });
    }

    fn generation(&self, channel: i64) -> u64 {
        self.generations.get(&channel).copied().unwrap_or(0)
    }

    fn draft_generation(&self, channel: i64) -> u64 {
        self.draft_generations.get(&channel).copied().unwrap_or(0)
    }

    fn fetch(&mut self, channel: i64, mode: Mode) {
        if self.live_only.contains(&channel) {
            return;
        }
        let generation = self.generation(channel);
        let log = self.logs.entry(channel).or_default();
        let (before, after) = match mode {
            Mode::Latest => (None, None),
            Mode::Older => (log.msgs.first().map(|m| m.id), None),
            Mode::After => (None, log.msgs.last().map(|m| m.id)),
        };
        if mode == Mode::Older {
            log.loading_older = true;
        } else {
            log.loading = true;
        }
        let api = self.api.clone();
        self.spawn(async move { api.messages(channel, before, after).await }, move |res| Ev::History { channel, generation, mode, res });
    }

    /// Канал открыт в UI: загрузить историю, если её ещё нет (без права её читать загружать нечего).
    fn open(&mut self, channel: i64) {
        let log = self.logs.entry(channel).or_default();
        if self.live_only.contains(&channel) {
            log.loaded = true;
            log.reached_start = true;
        } else if !log.loaded && !log.loading && log.error.is_none() {
            self.fetch(channel, Mode::Latest);
        }
    }

    /// Канал сейчас на экране: загрузить историю; панели у поля ввода теперь его.
    fn show_channel(&mut self, channel: i64) {
        self.shown = Some(channel);
        self.open(channel);
    }

    // ------------------------------------------------------------ доступ к каналам

    /// Каналы без права читать историю: запросов истории в них нет, хранятся только новые сообщения. Ранние сообщения
    /// этих каналов переходят в ленты; они же возвращаются (для непрочитанных).
    pub fn set_live_only(&mut self, ids: HashSet<i64>) -> Vec<Message> {
        self.live_only = ids;
        let early: Vec<Message> = match &mut self.early {
            Some(early) => self.live_only.iter().filter_map(|id| early.remove(id)).flatten().collect(),
            None => Vec::new(),
        };
        for m in &early {
            self.store(m.clone());
        }
        early
    }

    /// Раскладки загружены: оставшиеся ранние сообщения не нужны — история их каналов загрузится при открытии.
    pub fn end_early(&mut self) {
        self.early = None;
    }

    /// Канал пропал: убрать ленту, отправляемое, черновик, вложения в памяти и всё, что по нему открыто.
    pub fn forget_channel(&mut self, id: i64) {
        self.reset_log(id);
        self.logs.remove(&id);
        self.drafts.remove(&id);
        *self.draft_generations.entry(id).or_default() += 1;
        // вместо этого канала откроется другой — следующий выбор отправился бы в него
        if self.shown == Some(id) {
            self.shown = None;
            self.sticker_menu = false;
            self.emoji_menu = false;
            self.gif_menu = false;
        }
        if self.delete_confirm.as_ref().is_some_and(|(ch, _, _)| *ch == id) {
            self.delete_confirm = None;
        }
        // поле ввода помнит текст черновика для отмены (Ctrl+Z)
        self.ctx.data_mut(|d| d.remove::<egui::text_edit::TextEditState>(Id::new(("composer", id))));
    }

    /// Историю читать больше нельзя: убрать загруженное; черновик и отправляемое остаются.
    pub fn clear_history(&mut self, id: i64) {
        self.reset_log(id);
    }

    /// Историю снова можно читать: загрузить заново (неоткрытый канал загрузится при открытии).
    pub fn reload_history(&mut self, id: i64) {
        if self.reset_log(id) {
            self.fetch(id, Mode::Latest);
        }
    }

    /// Убрать сообщения канала и начать новое поколение: ответы на прежние запросы их не вернут. false — ленты не было.
    fn reset_log(&mut self, channel: i64) -> bool {
        *self.generations.entry(channel).or_default() += 1;
        if let Some(early) = &mut self.early {
            early.remove(&channel);
        }
        let Some(log) = self.logs.get_mut(&channel) else { return false };
        let old = std::mem::take(log);
        log.outbox = old.outbox;
        self.forget_messages(&old.msgs);
        self.drop_attachments(old.deleted_attachments);
        true
    }

    /// Сообщений больше нет в ленте: закрыть их меню и окна, выгрузить их вложения.
    fn forget_messages(&mut self, msgs: &[Message]) {
        let has = |id: i64| msgs.iter().any(|m| m.id == id);
        if self.msg_menu.is_some_and(|(id, _)| has(id)) {
            self.msg_menu = None;
        }
        if self.delete_confirm.as_ref().is_some_and(|(_, id, _)| has(*id)) {
            self.delete_confirm = None;
        }
        if self.react_menu.is_some_and(has) {
            self.react_menu = None;
        }
        if self.react_picker.is_some_and(|(id, _)| has(id)) {
            self.react_picker = None;
        }
        self.drop_attachments(msgs.iter().flat_map(|m| m.attachments.iter().map(|a| a.id)));
    }

    /// Выгрузить вложения (картинки, GIF и их кадры); начатые загрузки их не вернут.
    fn drop_attachments(&mut self, ids: impl IntoIterator<Item = i64>) {
        for id in ids {
            let (key, frames) = (id.to_string(), format!("{id}@"));
            self.images.remove(&id);
            self.image_lru.retain(|k| k != key);
            self.gifs.remove(&id);
            self.anims.retain(|k, _| !k.starts_with(&frames));
            self.anim_lru.retain(|k| !k.starts_with(&frames));
            if self.lightbox == Some(id) {
                self.lightbox = None;
            }
        }
    }

    /// Новое сообщение — в загруженную ленту. Неоткрытый канал его не хранит (загрузит при открытии), а канал без
    /// истории — до `LIVE_MAX` последних: больше их взять неоткуда. Пока раскладки не загружены, такие каналы ещё
    /// неизвестны, поэтому сообщения откладываются отдельно от лент: ЛС и обычные каналы это не затрагивает.
    fn store(&mut self, message: Message) {
        let channel = message.channel_id;
        if self.live_only.contains(&channel) {
            merge(&mut self.logs.entry(channel).or_default().msgs, vec![message]);
            self.trim_live(channel);
            return;
        }
        if let Some(early) = &mut self.early {
            let list = early.entry(channel).or_default();
            merge(list, vec![message.clone()]);
            if list.len() > LIVE_MAX {
                list.remove(0);
            }
        }
        if let Some(log) = self.logs.get_mut(&channel)
            && log.loaded
        {
            merge(&mut log.msgs, vec![message]);
        }
    }

    /// Канал без истории: оставить последние `LIVE_MAX` сообщений, вложения остальных выгрузить.
    fn trim_live(&mut self, channel: i64) {
        if !self.live_only.contains(&channel) {
            return;
        }
        let Some(log) = self.logs.get_mut(&channel) else { return };
        let extra = log.msgs.len().saturating_sub(LIVE_MAX);
        let old: Vec<Message> = log.msgs.drain(..extra).collect();
        for m in &old {
            log.heights.remove(&m.id);
        }
        self.forget_messages(&old);
    }

    // ------------------------------------------------------------ события

    /// Следующее событие сервера. Остальное (ответы, картинки) разбирается здесь же, строго по порядку очереди:
    /// приложение сверяет событие с моделью, отдаёт в `on_server`, применяет к модели и только потом берёт следующее.
    pub fn next_event(&mut self) -> Option<ServerEvent> {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                Ev::History { channel, generation, mode, res } => {
                    if generation == self.generation(channel) {
                        self.on_history(channel, mode, res);
                    }
                }
                Ev::Sent { channel, generation, local, res } => {
                    // сообщения с тех пор убрали: закончить только отправку, если она ещё на экране
                    let current = generation == self.generation(channel);
                    if !current && !self.logs.contains_key(&channel) {
                        continue;
                    }
                    let log = self.logs.entry(channel).or_default();
                    match res {
                        Ok(msg) => {
                            log.outbox.retain(|o| o.local != local);
                            if current {
                                merge(&mut log.msgs, vec![msg]);
                                log.scroll_to_bottom = true;
                                self.trim_live(channel);
                            }
                        }
                        Err(e) => {
                            if let Some(o) = log.outbox.iter_mut().find(|o| o.local == local) {
                                o.state = OutState::Failed(err_text(&e));
                            }
                        }
                    }
                }
                Ev::Server(e) => return Some(e),
                Ev::Disconnected { reason, fatal } => {
                    self.online = false;
                    self.stream_error = Some(reason);
                    if fatal {
                        self.unauthorized = true;
                        self.stream = None;
                    }
                }
                Ev::Image { id, req, res } => {
                    if !matches!(self.images.get(&id), Some(Img::Loading(r)) if *r == req) {
                        continue;
                    }
                    let img = match res {
                        Ok((ci, gif)) => {
                            if let Some(g) = gif {
                                self.gifs.insert(id, g);
                            }
                            Img::Ready(self.ctx.load_texture(format!("att-{id}"), ci, TextureOptions::LINEAR))
                        }
                        Err(e) => Img::Failed(e),
                    };
                    self.images.insert(id, img);
                }
                Ev::Anim { key, res } => {
                    if !matches!(self.anims.get(&key), Some(ChatAnim::Loading)) {
                        continue;
                    }
                    let a = match res {
                        Ok((frames, delays)) => {
                            let bytes = frames.iter().map(|f| f.pixels.len() * 4).sum();
                            let frames = frames.into_iter().enumerate().map(|(i, f)| self.ctx.load_texture(format!("gifa-{key}-{i}"), f, TextureOptions::LINEAR)).collect();
                            ChatAnim::Ready { frames, delays, bytes }
                        }
                        Err(_) => ChatAnim::Failed,
                    };
                    self.anims.insert(key, a);
                }
                Ev::Attach { channel, generation, res } => {
                    if generation != self.draft_generation(channel) {
                        continue;
                    }
                    let mut errors = Vec::new();
                    let mut added = Vec::new();
                    for r in res {
                        match r {
                            Ok(p) => {
                                let local = self.next_local;
                                self.next_local += 1;
                                let thumb = p.thumb.map(|t| self.ctx.load_texture(format!("thumb-{local}"), t, TextureOptions::LINEAR));
                                added.push(PendingImage { local, bytes: Arc::new(p.bytes), size: p.size, thumb, name: p.name });
                            }
                            Err(e) => errors.push(e),
                        }
                    }
                    let d = self.drafts.entry(channel).or_default();
                    d.error = None;
                    for img in added {
                        if d.images.len() >= limits::ATTACHMENTS_MAX {
                            errors.push(format!("Не больше {} вложений в одном сообщении.", limits::ATTACHMENTS_MAX));
                            break;
                        }
                        d.images.push(img);
                    }
                    if !errors.is_empty() {
                        errors.dedup();
                        d.error = Some(errors.join(" "));
                    }
                }
                Ev::Notice(text) => self.notice = Some((text, self.ctx.input(|i| i.time))),
                Ev::Deleted { channel, mid, res } => match res {
                    Ok(()) => self.remove_message(channel, mid),
                    Err(e) => self.notice = Some((format!("Не удалось удалить: {}", err_text(&e)), self.ctx.input(|i| i.time))),
                },
            }
        }
        None
    }

    fn on_history(&mut self, channel: i64, mode: Mode, res: ApiResult<Vec<Message>>) {
        let full_page = |v: &Vec<Message>| v.len() >= limits::HISTORY_PAGE as usize;
        let log = self.logs.entry(channel).or_default();
        match mode {
            Mode::Older => log.loading_older = false,
            _ => log.loading = false,
        }
        let list = match res {
            Ok(l) => l,
            Err(e) => {
                log.error = Some(err_text(&e));
                return;
            }
        };
        log.error = None;
        let more = full_page(&list);
        match mode {
            Mode::Latest => {
                log.loaded = true;
                log.reached_start = !more;
                merge(&mut log.msgs, list);
                log.scroll_to_bottom = true;
            }
            Mode::Older => {
                log.reached_start = !more;
                if !list.is_empty() {
                    log.prepended_from = Some(log.last_content_h);
                }
                merge(&mut log.msgs, list);
            }
            Mode::After => {
                merge(&mut log.msgs, list);
                if more {
                    // пропущено больше страницы — дочитать
                    self.fetch(channel, Mode::After);
                }
            }
        }
    }

    /// Событие, принятое приложением (`model::accept_event`).
    pub fn on_server(&mut self, e: &ServerEvent) {
        match e {
            ServerEvent::Hello | ServerEvent::Resync => {
                self.online = true;
                self.stream_error = None;
                // дочитать то, что могло прийти, пока потока не было
                let loaded: Vec<(i64, bool)> =
                    self.logs.iter().filter(|(_, l)| l.loaded).map(|(id, l)| (*id, l.msgs.is_empty())).collect();
                for (id, empty) in loaded {
                    self.fetch(id, if empty { Mode::Latest } else { Mode::After });
                }
            }
            ServerEvent::MessageCreated { message } => self.store(message.clone()),
            ServerEvent::MessageDeleted { channel_id, message_id } => self.remove_message(*channel_id, *message_id),
            ServerEvent::ReactionsChanged { channel_id, message_id, reactions } => {
                if let Some(m) = self.early.as_mut().and_then(|e| e.get_mut(channel_id)?.iter_mut().find(|m| m.id == *message_id)) {
                    m.reactions = reactions.clone();
                }
                if let Some(m) = self.logs.get_mut(channel_id).and_then(|l| l.msgs.iter_mut().find(|m| m.id == *message_id)) {
                    m.reactions = reactions.clone();
                }
            }
            ServerEvent::UserUpdated { user } => self.users_in.push(user.clone()),
            ServerEvent::MemberUpserted { member, .. } => self.users_in.push(member.user.clone()),
            // серверы, каналы, голос — дело модели
            _ => {}
        }
    }

    // ------------------------------------------------------------ отправка и вложения

    fn send(&mut self, channel: i64) {
        let d = self.drafts.entry(channel).or_default();
        let content = crate::emoji::expand_codes(d.text.trim());
        if content.is_empty() && d.images.is_empty() {
            return;
        }
        if content.chars().count() > limits::MESSAGE_MAX {
            d.error = Some(format!("Сообщение длиннее {} символов.", limits::MESSAGE_MAX));
            return;
        }
        let out = Outgoing {
            local: self.next_local,
            content,
            sticker: None,
            images: std::mem::take(&mut d.images),
            gif: None,
            state: OutState::Sending,
        };
        self.next_local += 1;
        d.text.clear();
        d.error = None;
        self.spawn_send(channel, &out);
        let log = self.logs.entry(channel).or_default();
        log.outbox.push(out);
        log.scroll_to_bottom = true;
    }

    fn spawn_send(&self, channel: i64, out: &Outgoing) {
        let api = self.api.clone();
        let content = out.content.clone();
        let sticker = out.sticker.clone();
        let files: Vec<(Arc<Vec<u8>>, String, bool)> = out.images.iter().map(|i| (i.bytes.clone(), i.name.clone(), i.thumb.is_none())).collect();
        let gif = out.gif.clone();
        let (local, generation) = (out.local, self.generation(channel));
        self.spawn(
            async move {
                let mut attachments = Vec::with_capacity(files.len() + 1);
                if let Some(url) = gif {
                    attachments.push(api.gif_attach(&url).await?.id);
                }
                for (bytes, name, file) in files {
                    attachments.push(api.upload((*bytes).clone(), &name, file).await?.id);
                }
                api.send_message(channel, &SendMessageRequest { content, attachments, sticker }).await
            },
            move |res| Ev::Sent { channel, generation, local, res },
        );
    }

    /// Отправить стикер (подпись — для старых клиентов).
    fn send_sticker(&mut self, channel: i64, id: &str) {
        let out = Outgoing { local: self.next_local, content: crate::reactions::fallback(id), sticker: Some(id.to_string()), images: Vec::new(), gif: None, state: OutState::Sending };
        self.next_local += 1;
        self.spawn_send(channel, &out);
        let log = self.logs.entry(channel).or_default();
        log.outbox.push(out);
        log.scroll_to_bottom = true;
    }

    pub fn debug_open_stickers(&mut self) {
        self.sticker_menu = true;
    }

    pub fn set_recent_emoji(&mut self, v: Vec<String>) {
        self.recent_emoji = v;
    }

    /// Недавние эмодзи изменились — сохранить.
    pub fn take_recent_emoji(&mut self) -> Option<Vec<String>> {
        std::mem::take(&mut self.recent_changed).then(|| self.recent_emoji.clone())
    }

    fn used_emoji(&mut self, e: &str) {
        crate::emoji::picker::push_recent(&mut self.recent_emoji, e);
        self.recent_changed = true;
    }

    /// Отладка (скриншоты): открыть панель эмодзи у поля ввода.
    pub fn debug_open_emoji(&mut self) {
        self.emoji_menu = true;
    }

    /// Права и цвета ников в канале, который сейчас рисуется (приложение ставит перед `ui`).
    pub fn set_access(&mut self, rights: ChatRights, name_colors: HashMap<i64, Color32>, in_server: bool) {
        self.in_server = in_server;
        self.rights = rights;
        self.name_colors = name_colors;
        if !rights.can_react(false) {
            self.react_menu = None;
            self.react_picker = None;
        }
    }

    /// Свои файлы прикреплять можно (иначе — короткая подсказка внизу).
    fn attach_allowed(&mut self) -> bool {
        let ok = self.rights.send && self.rights.attach;
        if !ok {
            self.notice = Some((if self.rights.send { "Нет права прикреплять файлы" } else { "Нет прав писать в этот канал" }.into(), self.ctx.input(|i| i.time)));
        }
        ok
    }

    fn delete_message(&self, channel: i64, mid: i64) {
        let api = self.api.clone();
        self.spawn(async move { api.delete_message(mid).await }, move |res| Ev::Deleted { channel, mid, res });
    }

    /// Убрать сообщение из ленты (удалено мной или пришло событие).
    fn remove_message(&mut self, channel: i64, mid: i64) {
        if let Some(list) = self.early.as_mut().and_then(|e| e.get_mut(&channel)) {
            list.retain(|m| m.id != mid);
        }
        if let Some(log) = self.logs.get_mut(&channel) {
            let deleted = log.msgs.iter().filter(|m| m.id == mid).flat_map(|m| m.attachments.iter().map(|a| a.id));
            log.deleted_attachments.extend(deleted);
            log.msgs.retain(|m| m.id != mid);
            log.heights.remove(&mid);
        }
        if self.msg_menu.is_some_and(|(id, _)| id == mid) {
            self.msg_menu = None;
        }
        if self.delete_confirm.as_ref().is_some_and(|(_, id, _)| *id == mid) {
            self.delete_confirm = None;
        }
    }

    fn ui_delete_confirm(&mut self, ui: &Ui) {
        let Some((channel, mid, preview)) = self.delete_confirm.clone() else { return };
        let (mut go, mut cancel) = (false, false);
        let r = kit::modal(ui.ctx(), "delete-message", "Удалить сообщение?", 420.0, |ui| {
            ui.label(RichText::new("Сообщение пропадёт у всех, вернуть его будет нельзя.").size(14.0).color(t::p().text_muted));
            if !preview.is_empty() {
                ui.add_space(10.0);
                Frame::new().fill(t::p().surface).stroke(Stroke::new(1.0, t::p().border)).corner_radius(CornerRadius::same(kit::R_ROW)).inner_margin(Margin::same(10)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(&preview).size(14.0).color(t::p().text));
                });
            }
            ui.add_space(16.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if kit::button(ui, kit::ButtonKind::Danger, "Удалить", Some(egui_phosphor::fill::TRASH)).clicked() {
                    go = true;
                }
                if kit::button(ui, kit::ButtonKind::Secondary, "Отмена", None).clicked() {
                    cancel = true;
                }
            });
        });
        if go {
            self.delete_confirm = None;
            self.delete_message(channel, mid);
        } else if cancel || r == kit::ModalResult::Closed {
            self.delete_confirm = None;
        }
    }

    pub fn set_me(&mut self, id: i64) {
        self.me_id = id;
    }

    /// Своя реакция: сразу на экране, потом запрос (сервер пришлёт точный список событием).
    fn react(&mut self, channel: i64, mid: i64, name: String, on: bool) {
        if let Some(m) = self.logs.get_mut(&channel).and_then(|l| l.msgs.iter_mut().find(|m| m.id == mid)) {
            crate::reactions::toggle(&mut m.reactions, &name, self.me_id, on);
        }
        let api = self.api.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        self.rt.spawn(async move {
            if let Err(e) = api.react(mid, &name, on).await {
                let _ = tx.send(Ev::Notice(format!("Реакция не сохранилась: {}", err_text(&e))));
                ctx.request_repaint();
            }
        });
    }

    fn retry(&mut self, channel: i64, local: u64) {
        let Some(log) = self.logs.get_mut(&channel) else { return };
        let Some(i) = log.outbox.iter().position(|o| o.local == local) else { return };
        log.outbox[i].state = OutState::Sending;
        let out = log.outbox.remove(i);
        self.spawn_send(channel, &out);
        self.logs.entry(channel).or_default().outbox.insert(i, out);
    }

    fn attach_bytes(&self, channel: i64, sources: Vec<Source>) {
        let generation = self.draft_generation(channel);
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        self.rt.spawn_blocking(move || {
            let res: Vec<Result<Prepared, String>> = sources.into_iter().filter_map(|s| s.load().transpose()).map(|r| r.and_then(|(b, name)| prepare_any(b, name))).collect();
            if !res.is_empty() {
                let _ = tx.send(Ev::Attach { channel, generation, res });
                ctx.request_repaint();
            }
        });
    }

    /// Ctrl+V без текста в буфере: картинка или скопированные в проводнике файлы.
    fn paste_from_clipboard(&self, channel: i64) {
        self.attach_bytes(channel, vec![Source::Clipboard]);
    }

    pub fn attach_files(&self, channel: i64, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            self.attach_bytes(channel, paths.into_iter().map(Source::File).collect());
        }
    }

    fn pick_files(&self, channel: i64) {
        let generation = self.draft_generation(channel);
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        self.rt.spawn_blocking(move || {
            let Some(paths) = rfd::FileDialog::new()
                .set_title("Прикрепить файлы")
                .set_parent(&crate::desktop::main_window())
                .add_filter("Все файлы", &["*"])
                .add_filter("Картинки", &["png", "jpg", "jpeg", "gif", "webp", "bmp"])
                .pick_files()
            else {
                return;
            };
            let res: Vec<Result<Prepared, String>> =
                paths.into_iter().filter_map(|p| Source::File(p).load().transpose()).map(|r| r.and_then(|(b, name)| prepare_any(b, name))).collect();
            let _ = tx.send(Ev::Attach { channel, generation, res });
            ctx.request_repaint();
        });
    }

    /// Отметить показ текстуры вложения; давние сверх бюджета выгружаются.
    fn touch_image(&mut self, id: i64) {
        let Some(Img::Ready(tex)) = self.images.get(&id) else { return };
        let (bytes, frame) = (tex.byte_size(), self.ctx.cumulative_pass_nr());
        for gone in self.image_lru.touch_at(&id.to_string(), bytes, frame) {
            if let Ok(g) = gone.parse::<i64>() {
                self.images.remove(&g);
                self.gifs.remove(&g);
            }
        }
    }

    /// Включить/выключить анимацию GIF в ленте.
    pub fn set_gif_animate(&mut self, on: bool) {
        self.play_gifs = on;
        self.gif_picker.set_animate(on);
    }

    /// Текущий кадр анимированного GIF вложения в размере показа `size`; None — не GIF, играть нельзя
    /// или нет свободного места (одновременно играют не больше `GIF_SLOTS`); тогда рисуется первый кадр.
    fn gif_tex(&mut self, id: i64, base: &TextureHandle, size: egui::Vec2, use_slot: bool) -> Option<TextureHandle> {
        // GIF — содержимое сообщения, а не украшение: общий уровень «Анимации» (и системная настройка Windows) на него не влияет
        if !self.play_gifs || !crate::anim::window_active(&self.ctx) {
            return None;
        }
        let bytes = self.gifs.get(&id)?.clone();
        if use_slot {
            let pass = self.ctx.cumulative_pass_nr();
            if self.gif_seen.0 != pass {
                self.gif_prev = std::mem::take(&mut self.gif_seen.1);
                self.gif_seen.0 = pass;
            }
            if !self.gif_seen.1.contains(&id) {
                self.gif_seen.1.push(id);
            }
            if !gif_slot_ok(&self.gif_prev, id, GIF_SLOTS) {
                return None;
            }
        }
        let ppp = self.ctx.pixels_per_point();
        let bs = base.size_vec2();
        let w = (((size.x * ppp) / 32.0).ceil() * 32.0).clamp(64.0, 512.0) as u32;
        let h = ((w as f32 * bs.y / bs.x.max(1.0)).round() as u32).max(1);
        let key = format!("{id}@{w}x{h}");
        match self.anims.get(&key) {
            Some(ChatAnim::Ready { frames, delays, bytes }) => {
                let t_ms = (self.ctx.input(|i| i.time) * 1000.0) as u64;
                let (i, next) = crate::anim_img::frame_at(delays, t_ms);
                let tex = frames.get(i).cloned();
                let nbytes = *bytes;
                self.ctx.request_repaint_after(Duration::from_millis(next.max(16) as u64));
                let frame = self.ctx.cumulative_frame_nr();
                for gone in self.anim_lru.touch_at(&key, nbytes, frame) {
                    self.anims.remove(&gone);
                }
                tex
            }
            Some(_) => None,
            None => {
                self.anims.insert(key.clone(), ChatAnim::Loading);
                let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
                self.rt.spawn_blocking(move || {
                    // одна анимация — не больше четверти бюджета (длинные GIF прореживаются)
                    let res = crate::anim_img::decode_frames_capped(&bytes, w, h, false, crate::anim_img::BUDGET_BYTES / 4);
                    let _ = tx.send(Ev::Anim { key, res });
                    ctx.request_repaint();
                });
                None
            }
        }
    }

    /// Гифка из поиска уходит сразу отдельным сообщением; черновик (текст, вложения) не трогается.
    fn send_gif(&mut self, channel: i64, url: String) {
        let out = Outgoing { local: self.next_local, content: String::new(), sticker: None, images: Vec::new(), gif: Some(url), state: OutState::Sending };
        self.next_local += 1;
        self.spawn_send(channel, &out);
        let log = self.logs.entry(channel).or_default();
        log.outbox.push(out);
        log.scroll_to_bottom = true;
    }

    fn request_image(&mut self, id: i64) {
        if self.images.contains_key(&id) {
            return;
        }
        self.image_req += 1;
        let req = self.image_req;
        self.images.insert(id, Img::Loading(req));
        let api = self.api.clone();
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let res = match api.attachment(id).await {
                Ok(bytes) => tokio::task::spawn_blocking(move || {
                    let gif = crate::anim_img::is_animated(&bytes).then(|| Arc::new(bytes.clone()));
                    decode_for_display(&bytes).map(|ci| (ci, gif))
                })
                .await
                .unwrap_or_else(|e| Err(format!("{e}"))),
                Err(e) => Err(e.message),
            };
            let _ = tx.send(Ev::Image { id, req, res });
            ctx.request_repaint();
        });
    }

    /// Скопировать картинку в буфер обмена (оригинал с сервера).
    fn copy_image(&self, id: i64) {
        let api = self.api.clone();
        self.spawn(
            async move {
                let bytes = api.attachment(id).await.map_err(|e| e.message)?;
                tokio::task::spawn_blocking(move || {
                    let img = image::load_from_memory(&bytes).map_err(|e| format!("{e}"))?.to_rgba8();
                    let (w, h) = img.dimensions();
                    arboard::Clipboard::new()
                        .and_then(|mut c| {
                            c.set_image(arboard::ImageData {
                                width: w as usize,
                                height: h as usize,
                                bytes: std::borrow::Cow::Owned(img.into_raw()),
                            })
                        })
                        .map_err(|e| format!("{e}"))
                })
                .await
                .map_err(|e| format!("{e}"))?
            },
            |r: Result<(), String>| {
                Ev::Notice(match r {
                    Ok(()) => "Картинка скопирована".into(),
                    Err(e) => format!("Не удалось скопировать: {e}"),
                })
            },
        );
    }

    /// Сохранить вложение: сначала выбор места, потом скачивание (файл может быть большим).
    fn save_image(&self, att: &Attachment) {
        let api = self.api.clone();
        let (id, ext, image) = (att.id, ext_of(&att.mime), att.is_image());
        let fname = if att.name.is_empty() { format!("murmur-{id}.{ext}") } else { att.name.clone() };
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        self.spawn(
            async move {
                let path = tokio::task::spawn_blocking(move || {
                    let mut dlg = rfd::FileDialog::new()
                        .set_title(if image { "Сохранить картинку" } else { "Сохранить файл" })
                        .set_parent(&crate::desktop::main_window())
                        .set_file_name(fname);
                    if image {
                        dlg = dlg.add_filter("Картинка", &[ext]);
                    }
                    dlg.save_file()
                })
                .await
                .map_err(|e| format!("{e}"))?;
                let Some(path) = path else { return Ok(None) };
                if !image {
                    let _ = tx.send(Ev::Notice("Скачиваю…".into()));
                    ctx.request_repaint();
                }
                let bytes = api.attachment(id).await.map_err(|e| e.message)?;
                let p2 = path.clone();
                tokio::task::spawn_blocking(move || std::fs::write(&p2, bytes)).await.map_err(|e| format!("{e}"))?.map_err(|e| format!("{e}"))?;
                Ok(Some(path))
            },
            |r: Result<Option<PathBuf>, String>| match r {
                Ok(Some(p)) => Ev::Notice(format!("Сохранено: {}", p.display())),
                Ok(None) => Ev::Notice(String::new()),
                Err(e) => Ev::Notice(format!("Не удалось сохранить: {e}")),
            },
        );
    }

    // ------------------------------------------------------------ UI

    /// Центр окна для текстового канала: лента + поле ввода. `modal` — поверх открыто окно: ввод — ему, а не чату.
    pub fn ui(&mut self, ui: &mut Ui, ch: &Channel, modal: bool, people: &People) {
        // свои окна чата — тоже окна: подтверждение удаления и просмотр картинки
        let modal = modal || self.delete_confirm.is_some() || self.lightbox_open();
        self.show_channel(ch.id);
        let composer_id = Id::new(("composer", ch.id));
        #[cfg(debug_assertions)]
        self.debug_script(ui, ch.id);
        self.handle_paste_and_drop(ui, ch.id, composer_id, modal);

        let panel = egui::Panel::bottom(Id::new(("chat-bottom", ch.id)))
            .resizable(false)
            .exact_size(self.composer_h)
            .show_separator_line(false)
            .frame(Frame::new().inner_margin(Margin { left: 24, right: 24, top: 6, bottom: 18 }))
            .show(ui, |ui| {
                // мерить содержимое, а не ui.min_rect(): у панели с exact_size он не меньше прошлой высоты — поле не сжималось после картинок
                let top = ui.cursor().top();
                ui.scope(|ui| self.ui_composer(ui, ch, composer_id, modal)).response.rect.bottom() - top
            });
        let need = (panel.inner + 24.0).ceil();
        if (need - self.composer_h).abs() > 0.5 {
            self.composer_h = need;
            ui.ctx().request_discard("chat: composer height changed");
        }
        egui::CentralPanel::no_frame().show(ui, |ui| self.ui_feed(ui, ch, people));

        self.ui_drop_overlay(ui);
        self.ui_delete_confirm(ui);
        self.ui_lightbox(ui);
        self.ui_notice(ui);
    }

    fn handle_paste_and_drop(&mut self, ui: &Ui, channel: i64, composer_id: Id, modal: bool) {
        let (dropped, text_paste, focused_window) = ui.input(|i| {
            (
                i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect::<Vec<_>>(),
                i.events.iter().any(|e| matches!(e, egui::Event::Paste(_))),
                i.focused,
            )
        });
        if !modal && !dropped.is_empty() && self.attach_allowed() {
            self.attach_files(channel, dropped);
            ui.memory_mut(|m| m.request_focus(composer_id));
        }
        // egui-winit отдаёт Ctrl+V только если в буфере есть текст. Картинку ловим сами: фронт нажатия Ctrl+V.
        let down = focused_window && ctrl_v_down();
        let edge = down && !self.paste_down;
        self.paste_down = down;
        let focus = ui.memory(|m| m.focused());
        let ours = focus.is_none() || focus == Some(composer_id);
        if edge && !text_paste && !modal && ours && self.attach_allowed() {
            self.paste_from_clipboard(channel);
            ui.memory_mut(|m| m.request_focus(composer_id));
        }
    }

    fn ui_feed(&mut self, ui: &mut Ui, ch: &Channel, people: &People) {
        let me_online = self.online;
        let live_only = self.live_only.contains(&ch.id);
        let stream_error = self.stream_error.clone();
        let log = self.logs.entry(ch.id).or_default();
        if !log.loaded {
            let r = ui.max_rect();
            match &log.error {
                Some(e) => {
                    let e = e.clone();
                    let area = Rect::from_center_size(r.center(), vec2(460.0, 110.0));
                    let mut retry = false;
                    ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
                        kit::notice(ui, kit::Notice::Error, &e, false);
                        ui.add_space(10.0);
                        ui.vertical_centered(|ui| {
                            retry = kit::button(ui, kit::ButtonKind::Primary, "Повторить", Some(egui_phosphor::fill::ARROW_CLOCKWISE)).clicked();
                        });
                    });
                    if retry {
                        log.error = None;
                        self.fetch(ch.id, Mode::Latest);
                    }
                }
                None => {
                    egui::Spinner::new().size(28.0).color(t::p().accent).paint_at(ui, Rect::from_center_size(r.center(), vec2(28.0, 28.0)));
                }
            }
            return;
        }
        if !me_online && let Some(err) = stream_error {
            let r = ui.max_rect();
            let p = ui.painter();
            let text = format!("{}  Нет связи с сервером — переподключаемся… ({})", ph::WIFI_SLASH, ellipsize(&err, 60));
            let g = p.layout_no_wrap(text, t::font(12.5), t::p().danger_text);
            let rr = Rect::from_center_size(pos2(r.center().x, r.top() + 16.0), g.size() + vec2(20.0, 8.0));
            p.rect_filled(rr, CornerRadius::same(10), t::p().danger_soft);
            p.galley(rr.center() - g.size() / 2.0, g, t::p().danger_text);
            ui.add_space(30.0);
        }

        let scroll_to_bottom = std::mem::take(&mut log.scroll_to_bottom);
        if scroll_to_bottom {
            log.shown_frames = 0;
        }
        log.shown_frames = log.shown_frames.saturating_add(1);
        let reached_start = log.reached_start;
        let loading_older = log.loading_older;
        let msgs = std::mem::take(&mut log.msgs);
        let mut heights = std::mem::take(&mut log.heights);
        let outbox = std::mem::take(&mut log.outbox);
        let mut act = FeedAct::None;
        let out = egui::ScrollArea::vertical()
            .id_salt(("chat-feed", ch.id))
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.add_space(12.0);
                if live_only {
                    if msgs.is_empty() && outbox.is_empty() {
                        ui.add_space((ui.available_height() * 0.25).max(20.0));
                        kit::cat_state(ui, kit::Cat::Peek, LIVE_EMPTY.0, LIVE_EMPTY.1, None);
                    }
                } else if reached_start && msgs.is_empty() && outbox.is_empty() {
                    // Пустой канал — кот и приглашение написать первым.
                    ui.add_space((ui.available_height() * 0.25).max(20.0));
                    let hint = if crate::dms::is_dm(ch) { format!("Напиши {} первым", ch.name) } else { format!("Напиши первым в #{}", ch.name) };
                    kit::cat_state(ui, kit::Cat::Peek, "Сообщений пока нет", &hint, None);
                } else if reached_start {
                    channel_intro(ui, &ch.name, crate::dms::is_dm(ch));
                } else {
                    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
                    if loading_older {
                        egui::Spinner::new().size(20.0).color(t::p().accent).paint_at(ui, Rect::from_center_size(r.center(), vec2(20.0, 20.0)));
                    }
                }
                let mut prev: Option<&Message> = None;
                for m in &msgs {
                    let new_day = prev.is_none_or(|p| day_of(p.created_at) != day_of(m.created_at));
                    let grouped = !new_day
                        && prev.is_some_and(|p| p.author.id == m.author.id && m.created_at - p.created_at < GROUP_GAP_SECS);
                    prev = Some(m);
                    // Строка целиком за пределами видимой области (с запасом) и её высота известна — не рисуем, только отступ.
                    let key = RowKey {
                        width: ui.available_width() as i32,
                        grouped,
                        new_day,
                        content: m.content.len(),
                        edited: m.edited_at,
                        reactions: m.reactions.len(),
                        attachments: m.attachments.len(),
                    };
                    let top = ui.cursor().min.y;
                    if let Some(rh) = heights.get(&m.id).filter(|rh| rh.key == key) {
                        let clip = ui.clip_rect();
                        if top + rh.h < clip.top() - CULL_MARGIN || top > clip.bottom() + CULL_MARGIN {
                            ui.add_space(rh.h);
                            continue;
                        }
                    }
                    if new_day {
                        day_separator(ui, m.created_at);
                    }
                    if let Some(a) = self.message_row(ui, m, grouped, people) {
                        act = a;
                    }
                    heights.insert(m.id, RowHeight { key, h: ui.cursor().min.y - top });
                }
                for o in &outbox {
                    if let Some(a) = outgoing_row(ui, o) {
                        act = a;
                    }
                }
                ui.add_space(8.0);
            });
        let log = self.logs.entry(ch.id).or_default();
        log.msgs = msgs;
        log.heights = heights;
        log.outbox = outbox;
        // старые сообщения добавились сверху — сдвигаем прокрутку на их высоту (кадр перерисовывается без скачка)
        if let Some(prev_h) = log.prepended_from.take() {
            let delta = out.content_size.y - prev_h;
            if delta > 0.0 {
                let mut st = out.state;
                st.offset.y += delta;
                st.store(ui.ctx(), out.id);
                ui.ctx().request_discard("chat: older messages prepended");
            }
        }
        log.last_content_h = out.content_size.y;
        #[cfg(debug_assertions)]
        if std::mem::take(&mut self.scroll_top) {
            let mut st = out.state;
            st.offset.y = 0.0;
            st.store(ui.ctx(), out.id);
            ui.ctx().request_repaint();
        }
        if scroll_to_bottom {
            let bottom = (out.content_size.y - out.inner_rect.height()).max(0.0);
            if (out.state.offset.y - bottom).abs() > 0.5 {
                let mut st = out.state;
                st.offset.y = bottom;
                st.store(ui.ctx(), out.id);
                ui.ctx().request_discard("chat: scroll to bottom");
            }
        }
        let near_top = out.state.offset.y < LOAD_OLDER_MARGIN;
        let settled = log.shown_frames > 3 && out.content_size.y > out.inner_rect.height();
        if settled && near_top && !log.reached_start && !log.loading_older && log.error.is_none() && !log.msgs.is_empty() {
            self.fetch(ch.id, Mode::Older);
        }
        match act {
            FeedAct::None => {}
            FeedAct::Retry(local) => self.retry(ch.id, local),
            FeedAct::Discard(local) => self.logs.entry(ch.id).or_default().outbox.retain(|o| o.local != local),
            FeedAct::Open(id) => self.lightbox = Some(id),
            FeedAct::Copy(id) => self.copy_image(id),
            FeedAct::Save(att) => self.save_image(&att),
            FeedAct::Delete { mid, confirm } => {
                if confirm {
                    let preview = self.logs.get(&ch.id).and_then(|l| l.msgs.iter().find(|m| m.id == mid)).map(delete_preview).unwrap_or_default();
                    self.delete_confirm = Some((ch.id, mid, preview));
                } else {
                    self.delete_message(ch.id, mid);
                }
            }
            FeedAct::ReloadImage(id) => {
                self.images.remove(&id);
            }
            FeedAct::React { mid, name, on } => {
                self.react_menu = None;
                self.react(ch.id, mid, name, on);
            }
        }
    }

    /// Одна строка ленты: шапка группы (аватар, имя, время) или продолжение, текст и картинки.
    fn message_row(&mut self, ui: &mut Ui, m: &Message, grouped: bool, people: &People) -> Option<FeedAct> {
        self.att_secondary = false;
        let author = people.resolve(crate::people::from_author(&m.author));
        let mut act = None;
        let gutter = 56.0;
        let top_pad = if grouped { 3.0 } else { 16.0 };
        ui.add_space(top_pad);
        let start = ui.cursor().min;
        let full_w = ui.available_width();
        // фон при наведении — рисуем под строкой после раскладки
        let bg_idx = ui.painter().add(egui::Shape::Noop);
        let inner = ui.horizontal_top(|ui| {
            ui.add_space(gutter);
            ui.vertical(|ui| {
                ui.set_width(full_w - gutter - 24.0);
                ui.spacing_mut().item_spacing.y = 3.0;
                if !grouped {
                    // высота строки по тексту, а не по interact_size (34 px): иначе между именем и сообщением большой зазор.
                    // Выставлять надо ДО horizontal — он берёт минимальную высоту строки в момент вызова.
                    ui.scope(|ui| {
                        ui.spacing_mut().interact_size.y = 18.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let color = nick_color(self.name_colors.get(&m.author.id).copied(), self.in_server, || t::avatar_color(&author.name));
                            ui.label(RichText::new(author.shown_name()).font(t::semibold(15.0)).color(color));
                            ui.label(RichText::new(time_label(m.created_at, true)).size(12.0).color(t::p().text_muted));
                        });
                    });
                }
                let sticker = m.sticker.as_deref().and_then(crate::reactions::sticker_cat);
                if !m.content.is_empty() && !(sticker.is_some() && crate::reactions::is_fallback(&m.content)) {
                    crate::emoji::paint::label(ui, &m.content, t::font(15.0), t::p().text, true);
                }
                if let Some(cat) = sticker {
                    let (r, _) = ui.allocate_exact_size(vec2(STICKER, STICKER), Sense::hover());
                    kit::cat_figure(ui.painter(), r, cat);
                }
                for a in &m.attachments {
                    if let Some(x) = self.attachment_view(ui, a) {
                        act = Some(x);
                    }
                }
                if !m.reactions.is_empty() {
                    ui.add_space(2.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                        for r in &m.reactions {
                            let Some(e) = crate::reactions::emoji(&r.name) else { continue };
                            let mine = crate::reactions::mine(r, self.me_id);
                            let who: Vec<String> = r.users.iter().map(|u| people.by_identity(&u.to_string()).map(|p| p.shown_name().to_string()).unwrap_or_else(|| format!("#{u}"))).collect();
                            // снять свою можно всегда
                            let enabled = mine || self.rights.can_react(true);
                            if reaction_chip(ui, e, r.users.len(), mine, enabled).on_hover_text(who.join(", ")).clicked() {
                                act = Some(FeedAct::React { mid: m.id, name: r.name.clone(), on: !mine });
                            }
                        }
                    });
                }
            });
        });
        let row = Rect::from_min_max(pos2(start.x, start.y - top_pad / 2.0), pos2(start.x + full_w, inner.response.rect.bottom() + 2.0));
        let hovered = ui.rect_contains_pointer(row);
        if hovered {
            ui.painter().set(bg_idx, egui::Shape::rect_filled(row, CornerRadius::same(kit::R_ROW), t::p().row_hover));
        }
        // удалить — при наведении (корзина левее реакции) и по ПКМ на строке
        let can_delete = m.author.id == self.me_id || self.rights.manage;
        let menu_here = self.msg_menu.is_some_and(|(id, _)| id == m.id);
        if can_delete && (hovered || menu_here) {
            let dr = Rect::from_center_size(pos2(row.right() - 56.0, row.top() + 14.0), vec2(30.0, 24.0));
            let resp = ui.interact(dr, Id::new(("del-btn", m.id)), Sense::click());
            ui.painter().rect_filled(dr, CornerRadius::same(8), if resp.hovered() { t::p().danger_soft } else { t::p().surface });
            ui.painter().rect_stroke(dr, CornerRadius::same(8), Stroke::new(1.0, t::p().border), StrokeKind::Inside);
            ui.painter().text(dr.center(), Align2::CENTER_CENTER, ph::TRASH, t::font(16.0), if resp.hovered() { t::p().danger_text } else { t::p().text_muted });
            if resp.on_hover_text("Удалить (Shift — без подтверждения)").clicked() {
                act = Some(FeedAct::Delete { mid: m.id, confirm: !ui.input(|i| i.modifiers.shift) });
            }
        }
        let mut opened_now = false;
        if can_delete && hovered && !self.att_secondary && ui.input(|i| i.pointer.secondary_clicked())
            && let Some(p) = ui.ctx().pointer_interact_pos()
        {
            self.msg_menu = Some((m.id, p));
            opened_now = true;
        }
        if let Some((id, pos)) = self.msg_menu
            && id == m.id
        {
            let mut picked = None;
            let area = egui::Area::new(Id::new(("msg-menu", m.id))).order(egui::Order::Foreground).fixed_pos(pos).constrain(true).show(ui.ctx(), |ui| {
                Frame::new().fill(t::p().surface).stroke(Stroke::new(1.0, t::p().border)).corner_radius(CornerRadius::same(10)).inner_margin(Margin::same(6)).show(ui, |ui| {
                    ui.set_width(220.0);
                    if kit::menu_item(ui, egui_phosphor::fill::TRASH, "Удалить сообщение", true).clicked() {
                        picked = Some(FeedAct::Delete { mid: m.id, confirm: !ui.input(|i| i.modifiers.shift) });
                    }
                });
            });
            if picked.is_some() {
                act = picked;
                self.msg_menu = None;
            } else if !opened_now && (ui.input(|i| i.pointer.any_click() || i.key_pressed(Key::Escape)) && !area.response.hovered()) {
                self.msg_menu = None;
            }
        }
        // «добавить реакцию» (любой эмодзи; уже стоящие — нажатием на них) — при наведении, справа сверху строки
        let menu_open = self.react_menu == Some(m.id) || self.react_picker.is_some_and(|(id, _)| id == m.id);
        if self.rights.can_react(false) && (hovered || menu_open) {
            let br = Rect::from_center_size(pos2(row.right() - 22.0, row.top() + 14.0), vec2(30.0, 24.0));
            let resp = ui.interact(br, Id::new(("react-btn", m.id)), Sense::click());
            ui.painter().rect_filled(br, CornerRadius::same(8), if resp.hovered() || menu_open { t::p().surface_2 } else { t::p().surface });
            ui.painter().rect_stroke(br, CornerRadius::same(8), Stroke::new(1.0, t::p().border), StrokeKind::Inside);
            ui.painter().text(br.center(), Align2::CENTER_CENTER, ph::SMILEY, t::font(16.0), if resp.hovered() { t::p().text } else { t::p().text_muted });
            if resp.on_hover_text("Реакция").clicked() {
                self.react_menu = if menu_open { None } else { Some(m.id) };
            }
            let mut open_picker = false;
            if self.react_menu == Some(m.id) {
                let mine: Vec<&str> = m.reactions.iter().filter(|r| crate::reactions::mine(r, self.me_id)).map(|r| r.name.as_str()).collect();
                let area = egui::Area::new(Id::new(("react-menu", m.id)))
                    .order(egui::Order::Foreground)
                    .fixed_pos(pos2(br.right() - 8.0 * 34.0 - 16.0, br.bottom() + 4.0))
                    .show(ui.ctx(), |ui| {
                        Frame::new().fill(t::p().surface).stroke(Stroke::new(1.0, t::p().border)).corner_radius(CornerRadius::same(10)).inner_margin(Margin::same(6)).show(ui, |ui| {
                            egui::Grid::new(("react-grid", m.id)).spacing(vec2(2.0, 2.0)).show(ui, |ui| {
                                for (i, (name, e)) in proto::REACTIONS.iter().enumerate() {
                                    let on = !mine.contains(name);
                                    let (r, resp) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
                                    if resp.hovered() || !on {
                                        ui.painter().rect_filled(r, CornerRadius::same(6), if on { t::p().row_hover } else { t::p().accent_soft });
                                    }
                                    if !crate::emoji::paint::paint(ui.painter(), Rect::from_center_size(r.center(), vec2(22.0, 22.0)), e) {
                                        ui.painter().text(r.center(), Align2::CENTER_CENTER, *e, t::font(20.0), t::p().text);
                                    }
                                    if resp.clicked() {
                                        act = Some(FeedAct::React { mid: m.id, name: name.to_string(), on });
                                    }
                                    if i % 8 == 7 {
                                        ui.end_row();
                                    }
                                }
                            });
                            let more = ui.add(egui::Button::new(RichText::new(format!("{}  Ещё эмодзи", ph::PLUS)).size(13.0).color(t::p().text_muted)).frame(false));
                            if more.clicked() {
                                open_picker = true;
                            }
                        });
                    });
                // клик мимо — закрыть
                if ui.input(|i| i.pointer.any_click()) && !area.response.hovered() && !ui.rect_contains_pointer(br) {
                    self.react_menu = None;
                }
            }
            if open_picker {
                self.react_menu = None;
                self.react_picker = Some((m.id, br));
                self.emoji_picker.reset();
            }
            if let Some((mid, a)) = self.react_picker.filter(|(id, _)| *id == m.id) {
                let recent = self.recent_emoji.clone();
                match self.emoji_picker.show(ui.ctx(), Id::new("react-emoji"), pos2(a.right(), a.bottom() + 4.0), Align2::RIGHT_TOP, a, &recent) {
                    crate::emoji::picker::PickerOut::Picked(e) => {
                        self.used_emoji(&e);
                        act = Some(FeedAct::React { mid, name: proto::reaction_name(&e), on: true });
                        self.react_picker = None;
                    }
                    crate::emoji::picker::PickerOut::Close => self.react_picker = None,
                    crate::emoji::picker::PickerOut::None => {}
                }
            }
        }
        let p = ui.painter();
        if !grouped {
            people.paint(p, pos2(start.x + 30.0, start.y + 19.0), 18.0, &author, 0.0, false);
        } else if hovered {
            p.text(pos2(start.x + 30.0, start.y + 11.0), Align2::CENTER_CENTER, time_label(m.created_at, false), t::font(11.0), t::p().text_muted);
        }
        act
    }

    fn attachment_view(&mut self, ui: &mut Ui, a: &Attachment) -> Option<FeedAct> {
        if !a.is_image() {
            let mut act = None;
            let (rect, resp) = ui.allocate_exact_size(vec2(FILE_CARD.x.min(ui.available_width()), FILE_CARD.y), Sense::click());
            paint_file_card(ui.painter(), rect, &a.name, a.size, resp.hovered(), false, true);
            if resp.secondary_clicked() {
                self.att_secondary = true;
            }
            let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(format!("{}\nНажмите, чтобы скачать", a.name));
            if resp.clicked() {
                act = Some(FeedAct::Save(a.clone()));
            }
            resp.context_menu(|ui| {
                if kit::menu_item(ui, egui_phosphor::fill::DOWNLOAD_SIMPLE, "Сохранить как…", false).clicked() {
                    act = Some(FeedAct::Save(a.clone()));
                    ui.close();
                }
            });
            return act;
        }
        self.request_image(a.id);
        let src = vec2(a.width.max(1) as f32, a.height.max(1) as f32);
        let max = vec2(IMG_MAX.x.min(ui.available_width()), IMG_MAX.y);
        let scale = (max.x / src.x).min(max.y / src.y).min(1.0);
        let size = (src * scale).max(vec2(48.0, 48.0));
        let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
        let p = ui.painter();
        let mut act = None;
        self.touch_image(a.id);
        let base = match self.images.get(&a.id) {
            Some(Img::Ready(tex)) => Some(tex.clone()),
            _ => None,
        };
        // место среди играющих — только видимым на экране (строки в запасе за краем ленты тоже рисуются)
        let anim = if ui.is_rect_visible(rect) { base.as_ref().and_then(|b| self.gif_tex(a.id, b, size, true)) } else { None };
        match self.images.get(&a.id) {
            Some(Img::Ready(tex)) => {
                let tex = anim.as_ref().unwrap_or(tex);
                egui::Image::new(tex).corner_radius(CornerRadius::same(kit::R_ROW)).paint_at(ui, rect);
                if resp.hovered() {
                    p.rect_stroke(rect, CornerRadius::same(kit::R_ROW), Stroke::new(2.0, t::p().accent), StrokeKind::Inside);
                }
                if resp.clicked() {
                    act = Some(FeedAct::Open(a.id));
                }
            }
            Some(Img::Failed(e)) => {
                p.rect(rect, CornerRadius::same(kit::R_ROW), t::p().surface_2, Stroke::new(1.0, t::p().border), StrokeKind::Inside);
                p.text(rect.center(), Align2::CENTER_CENTER, format!("{}  не загрузилась", ph::IMAGE_BROKEN), t::font(13.0), t::p().danger_text);
                let tip = format!("{e}\nНажмите, чтобы повторить");
                if resp.clicked() {
                    act = Some(FeedAct::ReloadImage(a.id));
                }
                resp.clone().on_hover_text(tip);
            }
            _ => {
                p.rect(rect, CornerRadius::same(kit::R_ROW), t::p().surface_2, Stroke::new(1.0, t::p().border), StrokeKind::Inside);
                egui::Spinner::new().size(20.0).color(t::p().text_muted).paint_at(ui, Rect::from_center_size(rect.center(), vec2(20.0, 20.0)));
            }
        }
        if resp.secondary_clicked() {
            self.att_secondary = true;
        }
        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        resp.context_menu(|ui| {
            if kit::menu_item(ui, egui_phosphor::fill::ARROWS_OUT, "Открыть", false).clicked() {
                act = Some(FeedAct::Open(a.id));
                ui.close();
            }
            if kit::menu_item(ui, egui_phosphor::fill::COPY, "Скопировать", false).clicked() {
                act = Some(FeedAct::Copy(a.id));
                ui.close();
            }
            if kit::menu_item(ui, egui_phosphor::fill::DOWNLOAD_SIMPLE, "Сохранить как…", false).clicked() {
                act = Some(FeedAct::Save(a.clone()));
                ui.close();
            }
        });
        act
    }

    /// Поле ввода. Пока поверх открыто окно (`modal`), оно не забирает фокус и не отвечает на клавиши подсказок и Enter:
    /// egui снимает фокус с закрытого окном поля только при его отрисовке, то есть после этих проверок.
    fn ui_composer(&mut self, ui: &mut Ui, ch: &Channel, id: Id, modal: bool) {
        if !self.rights.send {
            self.sticker_menu = false;
            self.emoji_menu = false;
            self.gif_menu = false;
            ui_composer_locked(ui);
            return;
        }
        let mut send = false;
        let mut pick = false;
        let sticker_open = self.sticker_menu;
        let mut toggle_stickers = false;
        let mut sticker_anchor: Option<Rect> = None;
        let mut sticker_pick: Option<&'static str> = None;
        let mut toggle_emoji = false;
        let mut toggle_gif = false;
        let mut gif_anchor: Option<Rect> = None;
        // подсказка :кодов: — (начало, курсор, список)
        let mut suggest: Option<(usize, usize, Vec<&'static crate::emoji::Entry>)> = None;
        let mut suggest_used: Option<String> = None;
        let mut emoji_anchor: Option<Rect> = None;
        let mut remove = None;
        let d = self.drafts.entry(ch.id).or_default();
        if let Some(e) = &d.error {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("{}  {e}", ph::WARNING_CIRCLE)).size(13.0).color(t::p().danger_text));
            });
        }
        let composer_rect = Frame::new()
            .fill(t::p().surface_2)
            .stroke(Stroke::new(1.0, if ui.memory(|m| m.has_focus(id)) { t::p().accent.gamma_multiply(0.7) } else { t::p().border }))
            .corner_radius(CornerRadius::same(kit::R_CARD))
            .inner_margin(Margin { left: 8, right: 8, top: 5, bottom: 5 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if !d.images.is_empty() {
                    ui.horizontal(|ui| {
                        ui.add_space(6.0);
                        ui.spacing_mut().item_spacing.x = 10.0;
                        for img in &d.images {
                            let w = if img.thumb.is_some() { THUMB } else { 230.0 };
                            let (r, _) = ui.allocate_exact_size(vec2(w, THUMB), Sense::hover());
                            match &img.thumb {
                                Some(th) => {
                                    let tsz = th.size_vec2();
                                    let fit = Rect::from_center_size(r.center(), tsz * (THUMB / tsz.x).min(THUMB / tsz.y));
                                    ui.painter().rect_filled(r, CornerRadius::same(8), t::p().bg);
                                    egui::Image::new(th).corner_radius(CornerRadius::same(6)).paint_at(ui, fit);
                                }
                                None => paint_file_card(ui.painter(), r, &img.name, img.bytes.len() as u64, false, false, false),
                            }
                            let x = Rect::from_center_size(r.right_top() + vec2(-11.0, 11.0), vec2(20.0, 20.0));
                            let xr = ui.interact(x, Id::new(("thumb-x", img.local)), Sense::click());
                            ui.painter().circle_filled(x.center(), 10.0, if xr.hovered() { t::p().danger } else { Color32::from_black_alpha(190) });
                            ui.painter().text(x.center(), Align2::CENTER_CENTER, ph::X, t::font(12.0), Color32::WHITE);
                            if xr.on_hover_text("Убрать").clicked() {
                                remove = Some(img.local);
                            }
                            let r2 = ui.interact(r, Id::new(("thumb", img.local)), Sense::hover());
                            r2.on_hover_text(if img.thumb.is_some() { format!("{}×{} · {}", img.size[0], img.size[1], human_size(img.bytes.len())) } else { format!("{} · {}", img.name, human_size(img.bytes.len())) });
                        }
                    });
                    ui.add_space(4.0);
                }
                // horizontal, а не with_layout: тот занимает всю высоту панели, и поле не сжималось обратно (после картинок)
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let attach = ui.add_enabled_ui(self.rights.attach, |ui| kit::icon_button(ui, ph::PLUS_CIRCLE, kit::IconState::Normal, "Прикрепить файл (или Ctrl+V, перетаскивание)"));
                    if attach.inner.on_disabled_hover_text("Нет права прикреплять файлы").clicked() {
                        pick = true;
                    }
                    let st = kit::icon_button(ui, ph::STICKER, if sticker_open { kit::IconState::Active } else { kit::IconState::Normal }, "Стикеры");
                    if st.clicked() {
                        toggle_stickers = true;
                    }
                    sticker_anchor = Some(st.rect);
                    let em = kit::icon_button(ui, ph::SMILEY, if self.emoji_menu { kit::IconState::Active } else { kit::IconState::Normal }, "Эмодзи");
                    if em.clicked() {
                        toggle_emoji = true;
                    }
                    emoji_anchor = Some(em.rect);
                    let gf = kit::icon_button(ui, ph::GIF, if self.gif_menu { kit::IconState::Active } else { kit::IconState::Normal }, "GIF");
                    if gf.clicked() {
                        toggle_gif = true;
                    }
                    gif_anchor = Some(gf.rect);
                    // :код — подсказка; стрелки/Tab/Enter/Esc забираем до поля ввода
                    let cursor = egui::text_edit::TextEditState::load(ui.ctx(), id).and_then(|s| s.cursor.char_range()).map(|r| usize::from(r.primary.index));
                    let q = cursor.filter(|_| !modal && ui.memory(|m| m.has_focus(id))).and_then(|c| crate::emoji::query_at_cursor(&d.text, c).map(|(s, q)| (s, c, q)));
                    if !modal && q.as_ref().map(|x| &x.2) != self.suggest_hidden.as_ref() {
                        self.suggest_hidden = None;
                    }
                    let list = match &q {
                        Some((_, _, q)) if self.suggest_hidden.is_none() => crate::emoji::suggest(q, 8),
                        _ => Vec::new(),
                    };
                    if let (Some((start, cur, qs)), false) = (q, list.is_empty()) {
                        let n = list.len();
                        self.suggest_sel = self.suggest_sel.min(n - 1);
                        let mut pick = false;
                        ui.input_mut(|i| {
                            if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                                self.suggest_sel = (self.suggest_sel + 1) % n;
                            }
                            if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                                self.suggest_sel = (self.suggest_sel + n - 1) % n;
                            }
                            if i.consume_key(Modifiers::NONE, Key::Escape) {
                                self.suggest_hidden = Some(qs.clone());
                            }
                            if i.consume_key(Modifiers::NONE, Key::Tab) || i.consume_key(Modifiers::NONE, Key::Enter) {
                                pick = true;
                            }
                        });
                        if pick {
                            let e = list[self.suggest_sel].emoji;
                            let pos = crate::emoji::apply_suggestion(&mut d.text, start, cur, e);
                            let mut st = egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
                            st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(pos))));
                            st.store(ui.ctx(), id);
                            suggest_used = Some(e.to_string());
                            self.suggest_sel = 0;
                        } else if self.suggest_hidden.is_none() {
                            suggest = Some((start, cur, list));
                        }
                    } else if !modal {
                        self.suggest_sel = 0;
                    }
                    let can_send = !d.text.trim().is_empty() || !d.images.is_empty();
                    let w = ui.available_width() - 40.0;
                    // Enter — отправить, Shift+Enter — новая строка
                    let enter = !modal
                        && ui.memory(|m| m.has_focus(id))
                        && ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift && !i.modifiers.ctrl && !i.modifiers.alt);
                    let text_c = t::p().text;
                    let mut layouter = |ui: &Ui, buf: &dyn egui::TextBuffer, wrap: f32| {
                        let job = ui.ctx().fonts_mut(|f| {
                            crate::emoji::paint::edit_job(buf.as_str(), t::font(15.0), text_c, wrap, |s| f.layout_no_wrap(s.to_string(), t::font(15.0), text_c).size().x)
                        });
                        ui.ctx().fonts_mut(|f| f.layout_job(job))
                    };
                    let edit = TextEdit::multiline(&mut d.text)
                        .layouter(&mut layouter)
                        .id(id)
                        .frame(egui::Frame::NONE)
                        .desired_rows(1)
                        .desired_width(w)
                        .font(t::font(15.0))
                        .margin(Margin::symmetric(4, 6))
                        .return_key(KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter))
                        .hint_text(RichText::new(if crate::dms::is_dm(ch) { format!("Написать {}", ch.name) } else { format!("Написать в #{}", ch.name) }).color(t::p().text_muted));
                    egui::ScrollArea::vertical().id_salt(("composer-scroll", ch.id)).max_height(200.0).min_scrolled_height(0.0).max_width(w).show(ui, |ui| {
                        let out = edit.show(ui);
                        crate::emoji::paint::overlay(ui.painter(), &out.galley, out.galley_pos, &t::font(15.0), crate::emoji::paint::EDIT_EMOJI_W - 2.0);
                    });
                    if enter {
                        send = true;
                    }
                    ui.add_enabled_ui(can_send, |ui| {
                        if kit::icon_button(ui, ph::PAPER_PLANE_RIGHT, if can_send { kit::IconState::Active } else { kit::IconState::Normal }, "Отправить (Enter)").clicked() {
                            send = true;
                        }
                    });
                });
                let n = d.text.chars().count();
                if n > limits::MESSAGE_MAX - 300 {
                    let color = if n > limits::MESSAGE_MAX { t::p().danger } else { t::p().text_muted };
                    ui.with_layout(egui::Layout::right_to_left(Align::Min), |ui| {
                        ui.label(RichText::new(format!("{n} / {}", limits::MESSAGE_MAX)).size(12.0).color(color));
                    });
                }
            })
            .response
            .rect;
        if let Some((start, cur, list)) = suggest {
            let w = composer_rect.width().min(420.0);
            egui::Area::new(Id::new("emoji-suggest")).order(egui::Order::Foreground).pivot(Align2::LEFT_BOTTOM).fixed_pos(composer_rect.left_top() - vec2(0.0, 6.0)).show(ui.ctx(), |ui| {
                Frame::new().fill(t::p().surface).stroke(Stroke::new(1.0, t::p().border)).corner_radius(CornerRadius::same(10)).inner_margin(Margin::same(6)).show(ui, |ui| {
                    ui.set_width(w);
                    ui.label(RichText::new("Эмодзи · Tab или Enter — вставить, Esc — скрыть").size(11.5).color(t::p().text_muted));
                    ui.add_space(2.0);
                    for (i, e) in list.iter().enumerate() {
                        let (r, resp) = ui.allocate_exact_size(vec2(w, 30.0), Sense::click());
                        if i == self.suggest_sel || resp.hovered() {
                            ui.painter().rect_filled(r, CornerRadius::same(6), if i == self.suggest_sel { t::p().accent_soft } else { t::p().row_hover });
                        }
                        crate::emoji::paint::paint(ui.painter(), Rect::from_min_size(pos2(r.left() + 6.0, r.center().y - 11.0), vec2(22.0, 22.0)), e.emoji);
                        let code = e.codes.first().cloned().unwrap_or_default();
                        let g = ui.painter().text(pos2(r.left() + 38.0, r.center().y), Align2::LEFT_CENTER, format!(":{code}:"), t::semibold(13.5), t::p().text);
                        ui.painter().text(pos2(g.right() + 10.0, r.center().y), Align2::LEFT_CENTER, e.ru_name, t::font(12.5), t::p().text_muted);
                        if resp.clicked() {
                            let pos = crate::emoji::apply_suggestion(&mut d.text, start, cur, e.emoji);
                            let mut st = egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
                            st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(pos))));
                            st.store(ui.ctx(), id);
                            ui.memory_mut(|m| m.request_focus(id));
                            suggest_used = Some(e.emoji.to_string());
                        }
                    }
                });
            });
        }
        if let Some(local) = remove {
            d.images.retain(|i| i.local != local);
            d.error = None;
        }
        if let Some(e) = suggest_used {
            self.used_emoji(&e);
        }
        if toggle_stickers {
            self.sticker_menu = !self.sticker_menu;
            self.emoji_menu = false;
            self.gif_menu = false;
        }
        if toggle_emoji {
            self.emoji_menu = !self.emoji_menu;
            self.sticker_menu = false;
            self.gif_menu = false;
            self.emoji_picker.reset();
        }
        // отладка (скриншоты): MURMUR_OPEN_GIF=1 — открыть панель GIF один раз
        #[cfg(debug_assertions)]
        if std::env::var_os("MURMUR_OPEN_GIF").is_some() {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                self.gif_menu = true;
                self.gif_picker.reset();
            });
        }
        if toggle_gif {
            self.gif_menu = !self.gif_menu;
            self.emoji_menu = false;
            self.sticker_menu = false;
            self.gif_picker.reset();
        }
        // панели GIF и эмодзи тоже ловят Enter и Esc — под окном не показываются
        if self.gif_menu && !modal && let Some(a) = gif_anchor {
            match self.gif_picker.show(ui.ctx(), Id::new("gif-menu"), pos2(a.left(), a.top() - 8.0), Align2::LEFT_BOTTOM, a) {
                crate::gif_picker::GifOut::Picked(item) => {
                    self.send_gif(ch.id, item.gif);
                    // Shift+клик — панель остаётся открытой (несколько гифок подряд)
                    if !ui.input(|i| i.modifiers.shift) {
                        self.gif_menu = false;
                        ui.memory_mut(|m| m.request_focus(id));
                    }
                }
                crate::gif_picker::GifOut::Close => self.gif_menu = false,
                crate::gif_picker::GifOut::None => {}
            }
        }
        if self.emoji_menu && !modal && let Some(a) = emoji_anchor {
            let recent = self.recent_emoji.clone();
            match self.emoji_picker.show(ui.ctx(), Id::new("emoji-menu"), pos2(a.left(), a.top() - 8.0), Align2::LEFT_BOTTOM, a, &recent) {
                crate::emoji::picker::PickerOut::Picked(e) => {
                    let mut st = egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
                    let at = st.cursor.char_range().map_or(usize::MAX, |r| r.primary.index.into());
                    let d = self.drafts.entry(ch.id).or_default();
                    let pos = crate::emoji::picker::insert_at(&mut d.text, at, &e);
                    st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(pos))));
                    st.store(ui.ctx(), id);
                    self.used_emoji(&e);
                    if !ui.input(|i| i.modifiers.shift) {
                        self.emoji_menu = false;
                        ui.memory_mut(|m| m.request_focus(id));
                    }
                }
                crate::emoji::picker::PickerOut::Close => {
                    self.emoji_menu = false;
                    ui.memory_mut(|m| m.request_focus(id));
                }
                crate::emoji::picker::PickerOut::None => {}
            }
        }
        if self.sticker_menu && let Some(a) = sticker_anchor {
            let area = egui::Area::new(Id::new("sticker-menu"))
                .order(egui::Order::Foreground)
                .pivot(Align2::LEFT_BOTTOM)
                .fixed_pos(pos2(a.left(), a.top() - 8.0))
                .show(ui.ctx(), |ui| {
                    Frame::new().fill(t::p().surface).stroke(Stroke::new(1.0, t::p().border)).corner_radius(CornerRadius::same(12)).inner_margin(Margin::same(8)).show(ui, |ui| {
                        ui.label(RichText::new("Стикеры").font(t::semibold(13.0)).color(t::p().text_muted));
                        ui.add_space(4.0);
                        egui::Grid::new("sticker-grid").spacing(vec2(4.0, 4.0)).show(ui, |ui| {
                            for (i, (sid, name)) in proto::STICKERS.iter().enumerate() {
                                let Some(cat) = crate::reactions::sticker_cat(sid) else { continue };
                                let (r, resp) = ui.allocate_exact_size(vec2(76.0, 76.0), Sense::click());
                                if resp.hovered() {
                                    ui.painter().rect_filled(r, CornerRadius::same(8), t::p().row_hover);
                                }
                                kit::cat_figure(ui.painter(), r.shrink(6.0), cat);
                                if resp.on_hover_text(*name).clicked() {
                                    sticker_pick = Some(sid);
                                }
                                if i % 4 == 3 {
                                    ui.end_row();
                                }
                            }
                        });
                    });
                });
            if !toggle_stickers && ui.input(|i| i.pointer.any_click()) && !area.response.hovered() && !a.contains(ui.ctx().pointer_hover_pos().unwrap_or_default()) {
                self.sticker_menu = false;
            }
        }
        if let Some(sid) = sticker_pick {
            self.sticker_menu = false;
            self.send_sticker(ch.id, sid);
        }
        if pick {
            self.pick_files(ch.id);
        }
        if send {
            self.send(ch.id);
            ui.memory_mut(|m| m.request_focus(id));
        }
        // Открыли канал — сразу можно печатать.
        if !modal && ui.memory(|m| m.focused().is_none()) {
            ui.memory_mut(|m| m.request_focus(id));
        }
    }

    fn ui_drop_overlay(&self, ui: &Ui) {
        let hovering = ui.input(|i| !i.raw.hovered_files.is_empty());
        if !hovering {
            return;
        }
        let r = ui.max_rect();
        let p = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, Id::new("drop-overlay")));
        p.rect_filled(r, CornerRadius::ZERO, Color32::from_black_alpha(170));
        let card = Rect::from_center_size(r.center(), vec2(360.0, 150.0));
        p.rect(card, CornerRadius::same(14), t::p().surface_2, Stroke::new(2.0, t::p().accent), StrokeKind::Inside);
        let (icon, text) = if self.rights.send && self.rights.attach { (ph::IMAGE, "Отпустите, чтобы прикрепить") } else { (ph::PROHIBIT, "Нет права прикреплять файлы") };
        p.text(card.center() - vec2(0.0, 22.0), Align2::CENTER_CENTER, icon, t::font(36.0), t::p().accent);
        p.text(card.center() + vec2(0.0, 26.0), Align2::CENTER_CENTER, text, t::semibold(16.0), t::p().text);
    }

    fn ui_lightbox(&mut self, ui: &Ui) {
        let Some(id) = self.lightbox else { return };
        let ctx = ui.ctx().clone();
        // consume: Esc не должен заодно снять фокус стрима и т. п. (U6)
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.lightbox = None;
            return;
        }
        let screen = ctx.content_rect();
        let mut close = false;
        egui::Area::new(Id::new("lightbox")).order(egui::Order::Foreground).fixed_pos(screen.min).show(&ctx, |ui| {
            let (r, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter().rect_filled(r, CornerRadius::ZERO, Color32::from_black_alpha(215));
            self.touch_image(id);
            let base = match self.images.get(&id) {
                Some(Img::Ready(tex)) => Some(tex.clone()),
                _ => None,
            };
            let area = r.shrink2(vec2(48.0, 56.0));
            let anim = base.as_ref().and_then(|b| {
                let ts = b.size_vec2();
                let s = (area.width() / ts.x).min(area.height() / ts.y).min(1.0);
                self.gif_tex(id, b, ts * s, false)
            });
            match self.images.get(&id) {
                Some(Img::Ready(tex)) => {
                    let tex = anim.as_ref().unwrap_or(tex);
                    let ts = tex.size_vec2();
                    let ts = base.as_ref().map_or(ts, |b| b.size_vec2());
                    let s = (area.width() / ts.x).min(area.height() / ts.y).min(1.0);
                    let ir = Rect::from_center_size(area.center(), ts * s);
                    egui::Image::new(tex).corner_radius(CornerRadius::same(6)).paint_at(ui, ir);
                }
                _ => {
                    egui::Spinner::new().size(32.0).color(t::p().accent).paint_at(ui, Rect::from_center_size(r.center(), vec2(32.0, 32.0)));
                }
            }
            ui.painter().text(pos2(r.center().x, r.bottom() - 24.0), Align2::CENTER_CENTER, "Esc или клик — закрыть · ПКМ по картинке в чате — скопировать / сохранить", t::font(12.5), t::p().text_muted);
            if resp.clicked() {
                close = true;
            }
        });
        if close {
            self.lightbox = None;
        }
    }

    fn ui_notice(&mut self, ui: &Ui) {
        let Some((text, at)) = &self.notice else { return };
        let now = ui.input(|i| i.time);
        if text.is_empty() || now - at > 3.0 {
            self.notice = None;
            return;
        }
        ui.ctx().request_repaint_after(Duration::from_millis(300));
        let r = ui.max_rect();
        let p = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, Id::new("chat-notice")));
        let g = p.layout_no_wrap(text.clone(), t::font(13.5), t::p().text);
        let rr = Rect::from_center_size(pos2(r.center().x, r.bottom() - 110.0), g.size() + vec2(28.0, 14.0));
        p.rect(rr, CornerRadius::same(10), t::p().surface_2, Stroke::new(1.0, t::p().border_strong), StrokeKind::Inside);
        p.galley(rr.center() - g.size() / 2.0, g, t::p().text);
    }
}

enum FeedAct {
    None,
    Retry(u64),
    Discard(u64),
    Open(i64),
    Copy(i64),
    Save(Attachment),
    ReloadImage(i64),
    React { mid: i64, name: String, on: bool },
    /// Удалить сообщение: `confirm` — сначала спросить (Shift+клик — сразу).
    Delete { mid: i64, confirm: bool },
}

/// Размер стикера в ленте.
const STICKER: f32 = 120.0;
/// Карточка файла (не картинки) в ленте.
const FILE_CARD: egui::Vec2 = vec2(300.0, 60.0);

/// Поле ввода без права писать: та же рамка, внутри — замок и «Нет прав писать в этот канал».
fn ui_composer_locked(ui: &mut Ui) {
    let p = t::p();
    Frame::new()
        .fill(p.surface_2)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(kit::R_CARD))
        .inner_margin(Margin { left: 16, right: 8, top: 5, bottom: 5 })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::hover());
            let g = ui.painter().text(pos2(r.left(), r.center().y), Align2::LEFT_CENTER, ph::LOCK_SIMPLE, t::font(17.0), p.text_faint);
            ui.painter().text(pos2(g.right() + 10.0, r.center().y), Align2::LEFT_CENTER, "Нет прав писать в этот канал", t::font(15.0), p.text_muted);
        });
}

/// Что показать в окне «Удалить сообщение?».
fn delete_preview(m: &Message) -> String {
    if !m.content.is_empty() && m.sticker.is_none() {
        ellipsize(&m.content, 160)
    } else if m.sticker.is_some() {
        "Стикер".into()
    } else if !m.attachments.is_empty() {
        format!("Вложений: {}", m.attachments.len())
    } else {
        String::new()
    }
}

/// Значок файла по расширению.
fn file_icon(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "zip" | "rar" | "7z" | "tar" | "gz" | "xz" | "bz2" => ph::FILE_ZIP,
        "pdf" => ph::FILE_PDF,
        "mp3" | "wav" | "ogg" | "flac" | "m4a" | "opus" | "aac" => ph::FILE_AUDIO,
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "wmv" => ph::FILE_VIDEO,
        "txt" | "md" | "log" | "doc" | "docx" | "rtf" | "odt" => ph::FILE_TEXT,
        "rs" | "py" | "js" | "ts" | "c" | "cpp" | "h" | "java" | "go" | "json" | "toml" | "yaml" | "yml" | "html" | "css" | "sh" => ph::FILE_CODE,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tif" | "tiff" | "psd" => ph::FILE_IMAGE,
        _ => ph::FILE,
    }
}

/// Карточка файла: значок, имя, размер; `hovered` — подсветка, `dim` — ещё отправляется, `download` — значок скачивания.
fn paint_file_card(p: &egui::Painter, r: Rect, name: &str, size: u64, hovered: bool, dim: bool, download: bool) {
    let pal = t::p();
    let a = if dim { 0.6 } else { 1.0 };
    p.rect(r, CornerRadius::same(kit::R_ROW), if hovered { pal.row_hover } else { pal.surface_2 }, Stroke::new(1.0, if hovered { pal.accent } else { pal.border }), StrokeKind::Inside);
    let ic = Rect::from_center_size(pos2(r.left() + 28.0, r.center().y), vec2(36.0, 36.0));
    p.rect_filled(ic, CornerRadius::same(8), pal.accent_soft.gamma_multiply(a));
    p.text(ic.center(), Align2::CENTER_CENTER, file_icon(name), t::font(22.0), pal.accent.gamma_multiply(a));
    let x = ic.right() + 12.0;
    let right = r.right() - if download { 40.0 } else { 30.0 };
    let max_chars = (((right - x) / 7.6).floor() as usize).max(8);
    p.text(pos2(x, r.center().y - 9.0), Align2::LEFT_CENTER, ellipsize(name, max_chars), t::semibold(14.5), pal.text.gamma_multiply(a));
    p.text(pos2(x, r.center().y + 11.0), Align2::LEFT_CENTER, human_size(size as usize), t::font(12.5), pal.text_muted.gamma_multiply(a));
    if download {
        p.text(pos2(r.right() - 22.0, r.center().y), Align2::CENTER_CENTER, ph::DOWNLOAD_SIMPLE, t::font(18.0), if hovered { pal.accent } else { pal.text_muted });
    }
}

/// Значок реакции под сообщением: эмодзи и сколько; своя — подсвечена. `enabled` = false — только посмотреть.
fn reaction_chip(ui: &mut Ui, emoji: &str, n: usize, mine: bool, enabled: bool) -> egui::Response {
    const E: f32 = 18.0;
    let g = ui.painter().layout_no_wrap(n.to_string(), t::font(14.0), if mine { t::p().accent } else { t::p().text });
    let (r, resp) = ui.allocate_exact_size(vec2(E + 6.0 + g.size().x + 18.0, E.max(g.size().y) + 8.0), if enabled { Sense::click() } else { Sense::hover() });
    let (fill, stroke) = if mine { (t::p().accent_soft, t::p().accent) } else if enabled && resp.hovered() { (t::p().row_hover, t::p().text_muted) } else { (t::p().surface_2, t::p().border) };
    ui.painter().rect(r, CornerRadius::same(255), fill, Stroke::new(1.0, stroke), StrokeKind::Inside);
    let er = Rect::from_min_size(pos2(r.left() + 9.0, r.center().y - E / 2.0), vec2(E, E));
    if !crate::emoji::paint::paint(ui.painter(), er, emoji) {
        ui.painter().text(er.center(), Align2::CENTER_CENTER, emoji, t::font(14.0), t::p().text);
    }
    ui.painter().galley(pos2(er.right() + 6.0, r.center().y - g.size().y / 2.0), g, t::p().text);
    if enabled { resp.on_hover_cursor(egui::CursorIcon::PointingHand) } else { resp }
}

fn outgoing_row(ui: &mut Ui, o: &Outgoing) -> Option<FeedAct> {
    let mut act = None;
    ui.add_space(4.0);
    ui.horizontal_top(|ui| {
        ui.add_space(56.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            if !o.content.is_empty() {
                crate::emoji::paint::label(ui, &o.content, t::font(15.0), t::p().text_muted, false);
            }
            if !o.images.is_empty() {
                ui.horizontal(|ui| {
                    for img in &o.images {
                        match &img.thumb {
                            Some(th) => {
                                let tsz = th.size_vec2();
                                let s = (THUMB / tsz.x).min(THUMB / tsz.y);
                                ui.add(egui::Image::new(th).fit_to_exact_size(tsz * s).corner_radius(CornerRadius::same(6)).tint(Color32::from_white_alpha(150)));
                            }
                            None => {
                                let (r, _) = ui.allocate_exact_size(vec2(FILE_CARD.x, THUMB.min(FILE_CARD.y)), Sense::hover());
                                paint_file_card(ui.painter(), r, &img.name, img.bytes.len() as u64, false, true, false);
                            }
                        }
                    }
                });
            }
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                match &o.state {
                    OutState::Sending => {
                        ui.add(egui::Spinner::new().size(12.0).color(t::p().text_muted));
                        ui.label(RichText::new(if o.gif.is_some() { "отправка GIF…" } else if o.images.is_empty() { "отправка…" } else { "загрузка вложений…" }).size(12.0).color(t::p().text_muted));
                    }
                    OutState::Failed(e) => {
                        ui.label(RichText::new(format!("{}  Не отправлено: {e}", ph::WARNING_CIRCLE)).size(12.5).color(t::p().danger_text));
                        if link(ui, "Повторить").clicked() {
                            act = Some(FeedAct::Retry(o.local));
                        }
                        if link(ui, "Удалить").clicked() {
                            act = Some(FeedAct::Discard(o.local));
                        }
                    }
                }
            });
        });
    });
    act
}

fn link(ui: &mut Ui, text: &str) -> egui::Response {
    ui.add(egui::Label::new(RichText::new(text).size(12.5).underline().color(t::p().text)).sense(Sense::click()))
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn channel_intro(ui: &mut Ui, name: &str, dm: bool) {
    ui.add_space(24.0);
    ui.horizontal(|ui| {
        ui.add_space(16.0);
        ui.vertical(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(64.0, 64.0), Sense::hover());
            ui.painter().circle_filled(r.center(), 32.0, t::p().accent_soft);
            let icon = if dm { egui_phosphor::fill::CHAT_CIRCLE } else { egui_phosphor::fill::HASH };
            ui.painter().text(r.center(), Align2::CENTER_CENTER, icon, t::icon_fill(32.0), t::p().accent);
            ui.add_space(6.0);
            if dm {
                ui.label(RichText::new(name).font(t::xbold(24.0)));
                ui.label(RichText::new(format!("Это начало вашей переписки с {name}.")).size(14.0).color(t::p().text_muted));
            } else {
                ui.label(RichText::new(format!("Добро пожаловать в #{name}")).font(t::xbold(24.0)));
                ui.label(RichText::new(format!("Это начало канала #{name}.")).size(14.0).color(t::p().text_muted));
            }
        });
    });
    ui.add_space(12.0);
}

fn day_separator(ui: &mut Ui, ts: i64) {
    ui.add_space(14.0);
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
    let p = ui.painter();
    let label = day_label(ts);
    let g = p.layout_no_wrap(label, t::bold(12.0), t::p().text_muted);
    let c = r.center();
    let half = g.size().x / 2.0 + 14.0;
    p.hline(r.left() + 16.0..=c.x - half, c.y, Stroke::new(1.0, t::p().border));
    p.hline(c.x + half..=r.right() - 16.0, c.y, Stroke::new(1.0, t::p().border));
    let pill = Rect::from_center_size(c, g.size() + vec2(18.0, 6.0));
    p.rect_filled(pill, CornerRadius::same(255), t::p().surface_3);
    p.galley(c - g.size() / 2.0, g, t::p().text_muted);
}

// ------------------------------------------------------------ поток событий (SSE)

async fn run_stream(api: Api, tx: std_mpsc::Sender<Ev>, ctx: egui::Context) {
    let mut backoff = Duration::from_secs(1);
    loop {
        let send = |ev: Ev| {
            let ok = tx.send(ev).is_ok();
            ctx.request_repaint();
            ok
        };
        match api.events().await {
            Ok(mut resp) => {
                let mut buf: Vec<u8> = Vec::new();
                let reason = loop {
                    match resp.chunk().await {
                        Ok(Some(b)) => {
                            buf.extend_from_slice(&b);
                            while let Some(end) = block_end(&buf) {
                                let block: Vec<u8> = buf.drain(..end).collect();
                                if let Some(ev) = parse_block(&block) {
                                    backoff = Duration::from_secs(1);
                                    if !send(Ev::Server(ev)) {
                                        return;
                                    }
                                }
                            }
                            if buf.len() > 4 * 1024 * 1024 {
                                break "слишком большое событие".to_string();
                            }
                        }
                        Ok(None) => break "сервер закрыл соединение".to_string(),
                        Err(e) => break if e.is_timeout() { "сервер не отвечает".to_string() } else { format!("{e}") },
                    }
                };
                log::info!("поток событий прервался: {reason}");
                if !send(Ev::Disconnected { reason, fatal: false }) {
                    return;
                }
            }
            Err(e) => {
                let fatal = e.is_unauthorized();
                log::info!("поток событий: {}", e.message);
                if !send(Ev::Disconnected { reason: e.message, fatal }) || fatal {
                    return;
                }
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

/// Конец первого блока SSE (после пустой строки), с учётом \r\n.
fn block_end(buf: &[u8]) -> Option<usize> {
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|i| i + 2);
    let crlf = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Блок SSE → событие. Комментарии (пинги) и незнакомые типы — None.
fn parse_block(block: &[u8]) -> Option<ServerEvent> {
    let text = String::from_utf8_lossy(block);
    let data: Vec<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .collect();
    if data.is_empty() {
        return None;
    }
    match serde_json::from_str(&data.join("\n")) {
        Ok(e) => Some(e),
        Err(e) => {
            log::debug!("событие пропущено ({e})");
            None
        }
    }
}

// ------------------------------------------------------------ картинки

enum Source {
    File(PathBuf),
    Clipboard,
}

impl Source {
    /// Байты картинки. `Ok(None)` — в буфере обмена нет картинки (молча ничего не делаем).
    fn load(self) -> Result<Option<(Vec<u8>, String)>, String> {
        match self {
            Source::File(p) => {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let meta = std::fs::metadata(&p).map_err(|e| format!("{name}: {e}"))?;
                if meta.is_dir() {
                    return Err(format!("{name}: это папка."));
                }
                // заведомо огромное не читаем целиком (картинку до ~64 МБ ещё можно пережать, файл — до 50 МБ)
                if meta.len() > 64 * 1024 * 1024 {
                    return Err(format!("{name}: файл больше {} МБ.", limits::FILE_MAX_BYTES / (1024 * 1024)));
                }
                std::fs::read(&p).map(|b| Some((b, name.clone()))).map_err(|e| format!("{name}: {e}"))
            }
            Source::Clipboard => {
                let mut cb = arboard::Clipboard::new().map_err(|e| format!("Буфер обмена: {e}"))?;
                if let Ok(img) = cb.get_image() {
                    let rgba = image::RgbaImage::from_raw(img.width as u32, img.height as u32, img.bytes.into_owned())
                        .ok_or("Буфер обмена: странная картинка")?;
                    return encode(&image::DynamicImage::ImageRgba8(rgba), image::ImageFormat::Png).map(|b| Some((b, String::new())));
                }
                // скопированный в проводнике файл
                if let Ok(files) = cb.get().file_list()
                    && let Some(f) = files.into_iter().next()
                {
                    return Source::File(f).load();
                }
                Ok(None)
            }
        }
    }
}

fn encode(img: &image::DynamicImage, fmt: image::ImageFormat) -> Result<Vec<u8>, String> {
    let mut out = std::io::Cursor::new(Vec::new());
    match fmt {
        image::ImageFormat::Jpeg => {
            let rgb = image::DynamicImage::ImageRgb8(img.to_rgb8());
            let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 88);
            rgb.write_with_encoder(enc).map_err(|e| format!("{e}"))?;
        }
        _ => img.write_to(&mut out, fmt).map_err(|e| format!("{e}"))?,
    }
    Ok(out.into_inner())
}

/// Проверить и подготовить картинку к отправке: формат, размер (большое — пережать в JPEG), миниатюра.
fn prepare(bytes: Vec<u8>) -> Result<Prepared, String> {
    let fmt = image::guess_format(&bytes).map_err(|_| "Можно прикрепить только картинку (PNG, JPEG, GIF, WebP).".to_string())?;
    let img = image::load_from_memory_with_format(&bytes, fmt).map_err(|e| format!("Картинка не читается: {e}"))?;
    // Анимацию не пережать в картинку незаметно (раньше GIF > 8 МБ молча становился статичным JPEG): честная ошибка.
    if fmt == image::ImageFormat::Gif {
        if bytes.len() > limits::IMAGE_MAX_BYTES {
            return Err(format!("GIF больше {} МБ — выберите файл поменьше.", limits::IMAGE_MAX_BYTES / (1024 * 1024)));
        }
        if img.width() > limits::IMAGE_MAX_SIDE || img.height() > limits::IMAGE_MAX_SIDE {
            return Err(format!("GIF больше {0}×{0} — выберите файл поменьше.", limits::IMAGE_MAX_SIDE));
        }
    }
    let sendable = matches!(fmt, image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::Gif | image::ImageFormat::WebP);
    let side = limits::IMAGE_MAX_SIDE;
    let mut work = img;
    let mut bytes = bytes;
    if work.width() > side || work.height() > side {
        work = work.resize(side, side, image::imageops::FilterType::Triangle);
        bytes = encode(&work, image::ImageFormat::Png)?;
    } else if !sendable {
        // BMP и прочее — в PNG
        bytes = encode(&work, image::ImageFormat::Png)?;
    }
    if bytes.len() > limits::IMAGE_MAX_BYTES {
        // большой скриншот: JPEG, при необходимости — меньше по размеру
        let mut s = side.min(work.width().max(work.height()));
        loop {
            let scaled = if s < work.width().max(work.height()) { work.resize(s, s, image::imageops::FilterType::Triangle) } else { work.clone() };
            bytes = encode(&scaled, image::ImageFormat::Jpeg)?;
            if bytes.len() <= limits::IMAGE_MAX_BYTES {
                work = scaled;
                break;
            }
            if s <= 1024 {
                return Err(format!("Картинка больше {} МБ.", limits::IMAGE_MAX_BYTES / (1024 * 1024)));
            }
            s = s * 3 / 4;
        }
    }
    let size = [work.width() as usize, work.height() as usize];
    let th = work.thumbnail(160, 160).to_rgba8();
    let thumb = ColorImage::from_rgba_unmultiplied([th.width() as usize, th.height() as usize], th.as_raw());
    Ok(Prepared { bytes, thumb: Some(thumb), size, name: String::new() })
}

/// Картинка — как картинка (превью, пережатие); всё остальное (и картинка, которую не подготовить) — файлом как есть.
fn prepare_any(bytes: Vec<u8>, name: String) -> Result<Prepared, String> {
    if image::guess_format(&bytes).is_ok()
        && let Ok(mut p) = prepare(bytes.clone())
    {
        p.name = name;
        return Ok(p);
    }
    let shown = if name.is_empty() { "Файл".to_string() } else { name.clone() };
    if bytes.is_empty() {
        return Err(format!("{shown}: файл пустой."));
    }
    if bytes.len() > limits::FILE_MAX_BYTES {
        return Err(format!("{shown}: файл больше {} МБ.", limits::FILE_MAX_BYTES / (1024 * 1024)));
    }
    let name = if name.is_empty() { "file".to_string() } else { name };
    Ok(Prepared { bytes, thumb: None, size: [0, 0], name })
}

/// Для ленты: декодировать (у GIF — первый кадр) и уменьшить до DECODE_MAX_SIDE.
fn decode_for_display(bytes: &[u8]) -> Result<ColorImage, String> {
    let mut img = image::load_from_memory(bytes).map_err(|e| format!("Картинка не читается: {e}"))?;
    if img.width() > DECODE_MAX_SIDE || img.height() > DECODE_MAX_SIDE {
        img = img.resize(DECODE_MAX_SIDE, DECODE_MAX_SIDE, image::imageops::FilterType::Triangle);
    }
    let rgba = img.to_rgba8();
    Ok(ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw()))
}

fn ext_of(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    }
}

#[cfg(windows)]
fn ctrl_v_down() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL};
    // GetKeyState — состояние на момент обрабатываемого сообщения окна (тот же поток, что и UI)
    let down = |vk: i32| unsafe { GetKeyState(vk) } as u16 & 0x8000 != 0;
    down(VK_CONTROL as i32) && down(0x56)
}

#[cfg(not(windows))]
fn ctrl_v_down() -> bool {
    false
}

// ------------------------------------------------------------ мелочи

/// Вставить/обновить сообщения, сохраняя порядок по id.
fn merge(list: &mut Vec<Message>, new: Vec<Message>) {
    for m in new {
        match list.binary_search_by_key(&m.id, |x| x.id) {
            Ok(i) => list[i] = m,
            Err(i) => list.insert(i, m),
        }
    }
}

fn err_text(e: &ApiError) -> String {
    if e.code == "validation" && !e.detail.is_empty() {
        let mut c = e.detail.chars();
        c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
    } else {
        e.message.clone()
    }
}

fn local(ts: i64) -> chrono::DateTime<Local> {
    Local.timestamp_opt(ts, 0).single().unwrap_or_else(Local::now)
}

fn day_of(ts: i64) -> chrono::NaiveDate {
    local(ts).date_naive()
}

const MONTHS: [&str; 12] =
    ["января", "февраля", "марта", "апреля", "мая", "июня", "июля", "августа", "сентября", "октября", "ноября", "декабря"];

fn day_label(ts: i64) -> String {
    let d = day_of(ts);
    let today = Local::now().date_naive();
    if d == today {
        "Сегодня".into()
    } else if Some(d) == today.pred_opt() {
        "Вчера".into()
    } else if d.year() == today.year() {
        format!("{} {}", d.day(), MONTHS[d.month0() as usize])
    } else {
        format!("{} {} {}", d.day(), MONTHS[d.month0() as usize], d.year())
    }
}

/// «14:05» (с днём, если не сегодня и `with_day`).
fn time_label(ts: i64, with_day: bool) -> String {
    let dt = local(ts);
    let hm = dt.format("%H:%M").to_string();
    if !with_day || dt.date_naive() == Local::now().date_naive() {
        hm
    } else if Some(dt.date_naive()) == Local::now().date_naive().pred_opt() {
        format!("вчера в {hm}")
    } else {
        format!("{}.{:02}.{} {hm}", dt.day(), dt.month(), dt.year())
    }
}

fn human_size(n: usize) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} МБ", n as f64 / (1024.0 * 1024.0))
    } else {
        format!("{} КБ", n.div_ceil(1024))
    }
}

fn ellipsize(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { s.chars().take(max - 1).collect::<String>() + "…" }
}

/// Цвет ника автора: цвет роли; без неё на сервере — нейтральный текст (решение владельца 28.11), в ЛС — цвет аватара.
fn nick_color(role: Option<Color32>, in_server: bool, avatar: impl FnOnce() -> Color32) -> Color32 {
    match role {
        Some(c) => c,
        None if in_server => t::p().text,
        None => avatar(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nick_color_neutral_on_server_without_role() {
        let role = Color32::from_rgb(1, 2, 3);
        let av = Color32::from_rgb(9, 9, 9);
        assert_eq!(nick_color(Some(role), true, || av), role);
        assert_eq!(nick_color(Some(role), false, || av), role);
        assert_eq!(nick_color(None, true, || av), t::p().text, "сервер без цветной роли — нейтральный");
        assert_eq!(nick_color(None, false, || av), av, "ЛС — цвет аватара");
    }

    #[test]
    fn gif_slots_go_to_newest_visible() {
        // видны 5 гифок: играют 4 самые новые, самая старая — первый кадр
        let prev = [10, 11, 12, 13, 14];
        assert!(!gif_slot_ok(&prev, 10, 4));
        assert!(gif_slot_ok(&prev, 11, 4));
        assert!(gif_slot_ok(&prev, 14, 4));
        // только что появилась новая (ещё не в прошлом кадре) — играет
        assert!(gif_slot_ok(&prev, 15, 4));
        assert!(gif_slot_ok(&[], 1, 4));
    }

    fn msg(id: i64) -> Message {
        Message {
            id,
            channel_id: 1,
            author: proto::Author { id: 1, name: "a".into(), display_name: None, avatar: None },
            content: format!("m{id}"),
            created_at: 0,
            edited_at: None,
            reply_to: None,
            attachments: vec![],
            reactions: Vec::new(),
            sticker: None,
        }
    }

    #[test]
    fn merge_keeps_order_and_dedups() {
        let mut v = vec![msg(2), msg(5)];
        merge(&mut v, vec![msg(7), msg(1), msg(5), msg(3)]);
        assert_eq!(v.iter().map(|m| m.id).collect::<Vec<_>>(), [1, 2, 3, 5, 7]);
    }

    #[test]
    fn sse_parsing() {
        let mut buf = b": ping\n\ndata: {\"type\":\"hello\"}\n\ndata: {\"type\":\"mess".to_vec();
        let mut got = vec![];
        while let Some(end) = block_end(&buf) {
            let b: Vec<u8> = buf.drain(..end).collect();
            got.push(parse_block(&b));
        }
        assert_eq!(got, vec![None, Some(ServerEvent::Hello)]);
        assert!(block_end(&buf).is_none(), "неполный блок ждёт продолжения");
        buf.extend_from_slice(b"age_created\",\"message\":{\"id\":1,\"channel_id\":2,\"author\":{\"id\":3,\"name\":\"\xd1\x8f\"},\"content\":\"x\",\"created_at\":5}}\r\n\r\n");
        let end = block_end(&buf).unwrap();
        match parse_block(&buf[..end]) {
            Some(ServerEvent::MessageCreated { message }) => assert_eq!(message.author.name, "я"),
            e => panic!("{e:?}"),
        }
        assert_eq!(parse_block(b"event: x\ndata: {\"type\":\"unknown_future\"}\n\n"), None);
    }

    #[test]
    fn prepare_png_and_reject_garbage() {
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(300, 200, image::Rgba([255, 0, 0, 255])));
        let png = encode(&img, image::ImageFormat::Png).unwrap();
        let p = prepare(png.clone()).unwrap();
        assert_eq!(p.size, [300, 200]);
        assert_eq!(p.bytes, png, "маленький PNG уходит как есть");
        let th = p.thumb.as_ref().unwrap();
        assert!(th.size[0] <= 160 && th.size[1] <= 160);
        assert!(prepare(b"not an image".to_vec()).is_err());
        // BMP → PNG
        let bmp = encode(&img, image::ImageFormat::Bmp);
        if let Ok(bmp) = bmp {
            let p = prepare(bmp).unwrap();
            assert!(p.bytes.starts_with(b"\x89PNG"));
        }
    }

    #[test]
    fn labels() {
        assert_eq!(human_size(1500), "2 КБ");
        assert_eq!(human_size(3 * 1024 * 1024), "3.0 МБ");
        let now = Local::now().timestamp();
        assert_eq!(day_label(now), "Сегодня");
        assert_eq!(day_label(now - 86_400), "Вчера");
    }

    /// Чат без сети: задачи ставятся в очередь рантайма, но никогда не выполняются.
    fn chat() -> (tokio::runtime::Runtime, Chat) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let chat = Chat::new(rt.handle().clone(), egui::Context::default(), Api::new("http://127.0.0.1:9", None));
        (rt, chat)
    }

    fn with_att(id: i64, att: i64) -> Message {
        Message { attachments: vec![Attachment { id: att, name: String::new(), mime: "image/png".into(), size: 1, width: 1, height: 1 }], ..msg(id) }
    }

    fn ids(chat: &Chat) -> Vec<i64> {
        chat.logs.get(&1).map(|l| l.msgs.iter().map(|m| m.id).collect()).unwrap_or_default()
    }

    /// Ответ на запрос истории, начатый в поколении `gen`.
    fn history(chat: &mut Chat, generation: u64, list: Vec<Message>) {
        chat.tx.send(Ev::History { channel: 1, generation, mode: Mode::Latest, res: Ok(list) }).unwrap();
        assert!(chat.next_event().is_none());
    }

    fn image() -> ColorImage {
        ColorImage::filled([1, 1], Color32::RED)
    }

    /// Загруженный канал 1: сообщение 5 с вложением 50 (картинка и GIF в памяти), черновик, отправляемое сообщение, меню.
    fn filled() -> (tokio::runtime::Runtime, Chat) {
        let (rt, mut c) = chat();
        c.open(1);
        history(&mut c, 0, vec![with_att(5, 50)]);
        c.images.insert(50, Img::Ready(c.ctx.load_texture("x", image(), TextureOptions::LINEAR)));
        c.touch_image(50);
        c.gifs.insert(50, Arc::new(vec![1]));
        c.anims.insert("50@64x64".into(), ChatAnim::Loading);
        c.anims.insert("500@64x64".into(), ChatAnim::Loading);
        c.drafts.entry(1).or_default().text = "отправляю".into();
        c.send(1);
        c.drafts.entry(1).or_default().text = "черновик".into();
        c.lightbox = Some(50);
        c.msg_menu = Some((5, pos2(0.0, 0.0)));
        c.delete_confirm = Some((1, 5, String::new()));
        c.react_menu = Some(5);
        c.react_picker = Some((5, Rect::NOTHING));
        (rt, c)
    }

    fn assert_no_content(c: &Chat) {
        assert!(c.images.is_empty() && c.gifs.is_empty(), "вложения канала выгружены");
        assert_eq!(c.anims.keys().collect::<Vec<_>>(), ["500@64x64"], "чужая анимация осталась");
        assert!(c.lightbox.is_none() && c.msg_menu.is_none() && c.delete_confirm.is_none());
        assert!(c.react_menu.is_none() && c.react_picker.is_none());
    }

    /// Чат на экране: канал 1 открыт, в черновике `text`. `window` — поверх открыто окно (настоящее, egui::Modal).
    struct OnScreen {
        _rt: tokio::runtime::Runtime,
        chat: Chat,
        people: People,
        window: bool,
    }

    impl OnScreen {
        fn new(text: &str, window: bool) -> Self {
            let (rt, mut chat) = chat();
            t::install_for_test(&chat.ctx);
            let people = People::new(rt.handle().clone(), chat.ctx.clone(), Api::new("http://127.0.0.1:9", None));
            chat.open(1);
            history(&mut chat, 0, vec![]);
            chat.drafts.entry(1).or_default().text = text.into();
            Self { _rt: rt, chat, people, window }
        }

        /// Кадр; возвращает, досталось ли нажатие `key` окну (оно рисуется после чата).
        fn frame(&mut self, key: Option<Key>) -> bool {
            let press = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(880.0, 560.0))),
                events: key.into_iter().map(press).collect(),
                ..Default::default()
            };
            let ch: Channel = serde_json::from_value(serde_json::json!({ "id": 1, "name": "общий", "kind": "text", "server_id": 1 })).unwrap();
            let mut left = false;
            let (chat, people, window) = (&mut self.chat, &self.people, self.window);
            let ctx = chat.ctx.clone();
            let mut out = ctx.run_ui(input, |ui| {
                chat.ui(ui, &ch, window, people);
                left |= key.is_some_and(|k| ui.input(|i| i.key_pressed(k)));
                if window {
                    kit::modal(ui.ctx(), "test-window", "Окно", 300.0, |ui| {
                        ui.label("текст");
                    });
                }
            });
            out.textures_delta.clear(); // рисовать нечем
            left
        }

        fn frames(&mut self) {
            for _ in 0..4 {
                self.frame(None);
            }
        }

        fn focused(&self) -> bool {
            self.chat.ctx.memory(|m| m.has_focus(Id::new(("composer", 1i64))))
        }

        fn draft(&self) -> &str {
            &self.chat.drafts[&1].text
        }

        fn sent(&self) -> usize {
            self.chat.logs[&1].outbox.len()
        }
    }

    #[test]
    fn enter_under_window_does_not_send_draft() {
        let mut s = OnScreen::new("черновик", true);
        for _ in 0..4 {
            s.frame(None);
            let focused = s.focused();
            s.frame(Some(Key::Enter));
            assert_eq!((s.sent(), s.draft()), (0, "черновик"));
            assert!(!focused, "поле не забирает фокус у окна");
        }
        // окно закрыли — снова сразу можно печатать и отправлять
        s.window = false;
        s.frames();
        assert!(s.focused());
        s.frame(Some(Key::Enter));
        assert_eq!((s.sent(), s.draft()), (1, ""));
        // окно открылось, когда поле ещё в фокусе
        let mut s = OnScreen::new("черновик", false);
        s.frames();
        assert!(s.focused());
        s.window = true;
        s.frame(Some(Key::Enter));
        assert_eq!((s.sent(), s.draft()), (0, "черновик"));
    }

    #[test]
    fn enter_under_chat_own_windows_does_not_send_draft() {
        let confirm: fn(&mut Chat) = |c| c.delete_confirm = Some((1, 5, String::new()));
        let lightbox: fn(&mut Chat) = |c| c.lightbox = Some(50);
        for open in [confirm, lightbox] {
            let mut s = OnScreen::new("черновик", false);
            s.frames();
            assert!(s.focused());
            open(&mut s.chat);
            for _ in 0..3 {
                s.frame(Some(Key::Enter));
                assert_eq!((s.sent(), s.draft()), (0, "черновик"));
            }
        }
    }

    /// Курсор стоит после `:кода`, в списке подсказок выбрана вторая.
    fn suggesting() -> OnScreen {
        let mut s = OnScreen::new(":hea", false);
        s.frames();
        let id = Id::new(("composer", 1i64));
        let mut st = egui::text_edit::TextEditState::load(&s.chat.ctx, id).unwrap_or_default();
        st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(4))));
        st.store(&s.chat.ctx, id);
        s.frame(Some(Key::ArrowDown));
        assert_eq!(s.chat.suggest_sel, 1, "подсказки открыты");
        s
    }

    #[test]
    fn suggestions_leave_keys_to_window() {
        for key in [Key::Enter, Key::Tab, Key::ArrowDown, Key::ArrowUp, Key::Escape] {
            let mut s = suggesting();
            s.window = true;
            assert!(s.frame(Some(key)), "{key:?} достаётся окну");
            assert_eq!((s.draft(), s.chat.suggest_sel, s.chat.suggest_hidden.as_deref(), s.sent()), (":hea", 1, None, 0), "{key:?}");
        }
        // без окна — как раньше
        for key in [Key::Enter, Key::Tab] {
            let mut s = suggesting();
            assert!(!s.frame(Some(key)));
            assert!(s.sent() == 0 && s.draft() != ":hea", "{key:?} вставляет эмодзи");
        }
    }

    #[test]
    fn forget_channel_drops_everything() {
        let (_rt, mut c) = filled();
        let local = c.logs[&1].outbox[0].local;
        c.forget_channel(1);
        assert!(!c.logs.contains_key(&1) && !c.drafts.contains_key(&1));
        assert_no_content(&c);
        // поздние ответы ничего не возвращают
        c.tx.send(Ev::Sent { channel: 1, generation: 0, local, res: Ok(msg(6)) }).unwrap();
        c.tx.send(Ev::Image { id: 50, req: 1, res: Ok((image(), Some(Arc::new(vec![1])))) }).unwrap();
        c.tx.send(Ev::Anim { key: "50@64x64".into(), res: Err(String::new()) }).unwrap();
        c.tx.send(Ev::Attach { channel: 1, generation: 0, res: vec![Ok(Prepared { bytes: vec![1], thumb: None, size: [0, 0], name: "f".into() })] }).unwrap();
        history(&mut c, 0, vec![msg(5)]);
        c.on_server(&ServerEvent::ReactionsChanged { channel_id: 1, message_id: 5, reactions: vec![] });
        c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 5 });
        assert!(!c.logs.contains_key(&1) && !c.drafts.contains_key(&1));
        assert_no_content(&c);
    }

    #[test]
    fn stale_history_response_is_dropped() {
        let (_rt, mut c) = chat();
        c.open(1);
        c.forget_channel(1);
        history(&mut c, 0, vec![msg(5)]);
        assert!(!c.logs.contains_key(&1), "ответ до потери доступа не создаёт ленту");
        // доступ вернули, канал открыт снова: прежний ответ не подходит и новому запросу не мешает
        c.open(1);
        history(&mut c, 0, vec![msg(5)]);
        assert!(!c.logs[&1].loaded && c.logs[&1].loading);
        history(&mut c, 1, vec![msg(7)]);
        assert_eq!(ids(&c), [7]);
        assert!(c.logs[&1].loaded);
    }

    #[test]
    fn stale_image_response_is_dropped() {
        let (_rt, mut c) = chat();
        c.request_image(50);
        let Some(&Img::Loading(old)) = c.images.get(&50) else { panic!("картинка не запрошена") };
        c.drop_attachments([50]);
        c.request_image(50);
        c.tx.send(Ev::Image { id: 50, req: old, res: Ok((image(), None)) }).unwrap();
        assert!(c.next_event().is_none());
        assert!(matches!(c.images.get(&50), Some(Img::Loading(_))), "ждём ответа на новый запрос");
    }

    #[test]
    fn clear_history_keeps_draft_and_outbox() {
        let (_rt, mut c) = filled();
        let local = c.logs[&1].outbox[0].local;
        c.set_live_only(HashSet::from([1]));
        c.clear_history(1);
        assert!(ids(&c).is_empty());
        assert_no_content(&c);
        assert_eq!(c.drafts[&1].text, "черновик");
        assert_eq!(c.logs[&1].outbox.len(), 1);
        // отправка закончилась: «отправляется» пропало, но сообщение из прежней истории не вернулось
        c.tx.send(Ev::Sent { channel: 1, generation: 0, local, res: Ok(msg(6)) }).unwrap();
        history(&mut c, 0, vec![msg(5)]);
        assert!(c.logs[&1].outbox.is_empty());
        assert!(ids(&c).is_empty());
    }

    #[test]
    fn live_only_never_requests_history() {
        let (_rt, mut c) = chat();
        c.set_live_only(HashSet::from([1]));
        c.on_server(&ServerEvent::MessageCreated { message: msg(5) });
        c.open(1);
        let l = &c.logs[&1];
        assert!(l.loaded && l.reached_start && !l.loading, "загружен, раньше ничего нет");
        c.on_server(&ServerEvent::Resync);
        c.on_server(&ServerEvent::Hello);
        c.fetch(1, Mode::Older);
        let l = &c.logs[&1];
        assert!(!l.loading && !l.loading_older);
        assert_eq!(ids(&c), [5], "накопленное осталось");
        // историю открыли — загружается заново
        c.set_live_only(HashSet::new());
        c.reload_history(1);
        assert!(c.logs[&1].loading && !c.logs[&1].loaded);
        history(&mut c, 1, vec![msg(4), msg(5)]);
        assert_eq!(ids(&c), [4, 5]);
    }

    #[test]
    fn live_only_keeps_unopened_messages() {
        let (_rt, mut c) = chat();
        c.end_early();
        c.set_live_only(HashSet::from([1]));
        c.on_server(&ServerEvent::MessageCreated { message: with_att(1, 50) });
        c.images.insert(50, Img::Failed(String::new()));
        for id in 2..=501 {
            c.on_server(&ServerEvent::MessageCreated { message: msg(id) });
        }
        assert_eq!(ids(&c), (2..=501).collect::<Vec<_>>(), "последние 500");
        assert!(c.images.is_empty(), "вложение вытесненного сообщения выгружено");
        c.on_server(&ServerEvent::MessageCreated { message: Message { channel_id: 2, ..msg(600) } });
        assert!(!c.logs.contains_key(&2), "неоткрытый обычный канал загрузится при открытии");
    }

    /// Пока раскладки не загружены, неизвестно, у каких каналов нет истории: их сообщения больше нигде не взять.
    #[test]
    fn early_messages_stay_only_in_live_only_channels() {
        let (_rt, mut c) = chat();
        c.on_server(&ServerEvent::MessageCreated { message: msg(5) });
        c.on_server(&ServerEvent::MessageCreated { message: msg(6) });
        c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 6 });
        c.on_server(&ServerEvent::MessageCreated { message: Message { channel_id: 2, ..msg(7) } });
        c.on_server(&ServerEvent::ReactionsChanged { channel_id: 1, message_id: 5, reactions: vec![proto::Reaction { name: "fire".into(), users: vec![2] }] });
        let kept = c.set_live_only(HashSet::from([1]));
        assert_eq!(kept.iter().map(|m| m.id).collect::<Vec<_>>(), [5]);
        assert_eq!(ids(&c), [5]);
        assert_eq!(c.logs[&1].msgs[0].reactions.len(), 1);
        assert!(!c.logs.contains_key(&2));
        assert!(c.set_live_only(HashSet::from([1])).is_empty(), "только один раз");
        c.end_early();
        assert!(c.set_live_only(HashSet::from([1, 2])).is_empty(), "остальные не нужны");
    }

    /// События и ответы разбираются строго по очереди: до раскладки — принимаются и потом вычищаются, после — отбрасываются.
    #[test]
    fn events_keep_stream_order() {
        use crate::model::{AccessChange, Model, accept_event};
        let channel: Channel = serde_json::from_str(r#"{"id":1,"name":"c","kind":"text","server_id":1,"my_perms":196608}"#).unwrap();
        let mut model = Model::with_me(5);
        model.set_servers(vec![proto::Server { id: 1, name: "s".into(), owner_id: 9, ..Default::default() }]);
        model.set_layout(1, proto::ChannelLayout { categories: vec![], channels: vec![channel] });
        let (_rt, mut c) = chat();
        c.open(1);
        c.tx.send(Ev::History { channel: 1, generation: 0, mode: Mode::Latest, res: Ok(vec![msg(1)]) }).unwrap();
        for e in [
            ServerEvent::MessageCreated { message: msg(2) },
            ServerEvent::LayoutChanged { server_id: 1, layout: proto::ChannelLayout { categories: vec![], channels: vec![] } },
            ServerEvent::MessageCreated { message: msg(3) },
        ] {
            c.tx.send(Ev::Server(e)).unwrap();
        }
        let mut seen = Vec::new();
        while let Some(e) = c.next_event() {
            if !accept_event(&model, &e) {
                continue;
            }
            c.on_server(&e);
            seen.push(ids(&c));
            model.apply(&e);
            for change in model.take_access_changes() {
                assert_eq!(change, AccessChange::Gone(1));
                c.forget_channel(1);
            }
        }
        assert_eq!(seen, [vec![1, 2], vec![1, 2]], "сообщение 3 не дошло до чата");
        assert!(!c.logs.contains_key(&1));
    }

    #[test]
    fn reaction_rights() {
        let r = ChatRights { send: true, attach: true, manage: false, history: true, new_reactions: false };
        assert!(r.can_react(true), "уже стоящую — с правом читать историю");
        assert!(!r.can_react(false), "новый эмодзи — только с правом добавлять реакции");
        assert!(ChatRights { new_reactions: true, ..r }.can_react(false));
        let blind = ChatRights { history: false, new_reactions: true, ..r };
        assert!(!blind.can_react(true) && !blind.can_react(false), "без истории ставить нельзя");
    }

    #[test]
    fn chat_rights_come_from_channel() {
        use proto::perm;
        let mut m = crate::model::Model::with_me(5);
        // владелец сервера: права канала от нового бэкенда всё равно важнее
        m.set_servers(vec![proto::Server { id: 1, name: "s".into(), owner_id: 5, ..Default::default() }]);
        let ch = |my_perms| Channel { my_perms, ..serde_json::from_str(r#"{"id":1,"name":"c","kind":"text","server_id":1}"#).unwrap() };
        let all = ChatRights { send: true, attach: true, manage: true, history: true, new_reactions: true };
        let none = ChatRights { send: false, attach: false, manage: false, history: false, new_reactions: false };
        assert_eq!(ChatRights::of(&m, &ch(None)), all);
        assert_eq!(ChatRights::of(&m, &ch(Some(0))), none);
        assert_eq!(ChatRights::of(&m, &ch(Some(perm::SEND_MESSAGES | perm::MANAGE_MESSAGES))), ChatRights { send: true, manage: true, ..none });
        assert_eq!(ChatRights::of(&m, &crate::dms::group_channel(1)), ChatRights { manage: false, ..all }, "ЛС");
    }

    #[test]
    fn gone_channel_closes_its_pickers() {
        let (_rt, mut c) = chat();
        c.show_channel(1);
        (c.sticker_menu, c.emoji_menu, c.gif_menu) = (true, true, true);
        c.forget_channel(1);
        assert!(!c.sticker_menu && !c.emoji_menu && !c.gif_menu, "иначе выбор ушёл бы в другой канал");
    }

    #[test]
    fn other_gone_channel_keeps_pickers() {
        let (_rt, mut c) = chat();
        c.show_channel(1);
        c.gif_menu = true;
        c.forget_channel(2);
        assert!(c.gif_menu, "пропал другой канал");
        // человек сам перешёл в канал 2 — панель теперь его, как и раньше
        c.show_channel(2);
        c.forget_channel(1);
        assert!(c.gif_menu);
        c.forget_channel(2);
        assert!(!c.gif_menu);
    }

    /// ЛС (и обычные каналы): удаление сообщения не выгружает вложения и не закрывает открытую картинку.
    #[test]
    fn dm_delete_keeps_attachments() {
        let (_rt, mut c) = filled();
        c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 5 });
        assert!(ids(&c).is_empty() && c.msg_menu.is_none() && c.delete_confirm.is_none());
        assert_eq!(c.lightbox, Some(50));
        assert!(matches!(c.images.get(&50), Some(Img::Ready(_))));
        assert!(c.gifs.contains_key(&50) && c.anims.contains_key("50@64x64"));
    }

    /// Но если канал пропал, выгружаются и вложения уже удалённых сообщений.
    #[test]
    fn gone_channel_drops_attachments_of_deleted_messages() {
        let (_rt, mut c) = filled();
        c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 5 });
        c.forget_channel(1);
        assert!(c.images.is_empty() && c.gifs.is_empty() && c.lightbox.is_none());
        assert!(!c.anims.contains_key("50@64x64"));
    }

    /// ЛС: до открытия и во время загрузки сообщения не хранятся, в том числе пока раскладки не загружены.
    #[test]
    fn dm_is_not_stored_before_load() {
        for early in [true, false] {
            let (_rt, mut c) = chat();
            if !early {
                c.end_early();
            }
            c.on_server(&ServerEvent::MessageCreated { message: msg(8) });
            assert!(!c.logs.contains_key(&1), "ЛС ещё не открыта");
            c.open(1);
            c.on_server(&ServerEvent::MessageCreated { message: msg(9) });
            history(&mut c, 0, vec![msg(7)]);
            c.end_early();
            assert_eq!(ids(&c), [7]);
            c.on_server(&ServerEvent::MessageCreated { message: msg(10) });
            assert_eq!(ids(&c), [7, 10]);
        }
    }

    /// ЛС: отправленное до загрузки истории остаётся в ленте, и полная страница его не вытесняет.
    #[test]
    fn dm_sent_message_survives_history_load() {
        let (_rt, mut c) = chat();
        c.end_early();
        c.drafts.entry(1).or_default().text = "x".into();
        c.send(1);
        let local = c.logs[&1].outbox[0].local;
        c.tx.send(Ev::Sent { channel: 1, generation: 0, local, res: Ok(msg(5)) }).unwrap();
        assert!(c.next_event().is_none());
        assert_eq!(ids(&c), [5]);
        let page = limits::HISTORY_PAGE as i64;
        history(&mut c, 0, (100..100 + page).map(msg).collect());
        assert_eq!(ids(&c).len() as i64, page + 1);
        assert_eq!(ids(&c)[0], 5);
    }

    /// Файл, который ещё готовится, переживает смену доступа к истории (как и черновик), но не пропажу канала.
    #[test]
    fn attach_survives_history_change() {
        let (_rt, mut c) = chat();
        let attach = |c: &mut Chat, generation| {
            let res = vec![Ok(Prepared { bytes: vec![1], thumb: None, size: [0, 0], name: "f".into() })];
            c.tx.send(Ev::Attach { channel: 1, generation, res }).unwrap();
            assert!(c.next_event().is_none());
            c.drafts.get(&1).map_or(0, |d| d.images.len())
        };
        c.clear_history(1);
        assert_eq!(attach(&mut c, 0), 1);
        c.reload_history(1);
        assert_eq!(attach(&mut c, 0), 2);
        c.forget_channel(1);
        assert_eq!(attach(&mut c, 0), 0, "канал пропал");
        assert_eq!(attach(&mut c, 1), 1, "выбран уже после возвращения доступа");
    }
}

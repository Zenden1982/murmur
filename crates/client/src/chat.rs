//! Текстовый чат (фаза 7, вариант A): история каналов с подгрузкой, новые сообщения в реальном времени (SSE),
//! картинки — Ctrl+V, перетаскивание, кнопка. Всё сетевое — в tokio, результаты — в UI через канал.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, mpsc as std_mpsc};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{Datelike, Local, TimeZone};
use eframe::egui::{
    self, Align, Align2, Color32, ColorImage, CornerRadius, Frame, Id, Key, KeyboardShortcut, Margin, Modifiers, Rect,
    RichText, Sense, Stroke, StrokeKind, TextEdit, TextureHandle, TextureOptions, Ui, pos2, vec2,
};
use egui_phosphor::regular as ph;
use proto::{Attachment, Author, Channel, Message, PublicUser, QuoteKind, ReplyQuote, SendMessageRequest, ServerEvent, limits};

use crate::api::{Api, ApiError, ApiResult};
use crate::chat_window::{Join, Side, edges, join};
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
    /// Дочитать после обрыва связи (номер — `Log::sync`: ответы прежних дочиток не подходят).
    After(u64),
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
    /// Страница вокруг цели перехода (`req` — `Jump::req`).
    Around { channel: i64, generation: u64, req: u64, res: ApiResult<Vec<Message>> },
    /// Страница окна (`req` — `Win::req`).
    WinPage { channel: i64, generation: u64, req: u64, side: Side, res: ApiResult<Vec<Message>> },
    /// Последние сообщения канала — для проверки, что между окном и лентой нет пропуска.
    WinLatest { channel: i64, generation: u64, req: u64, res: ApiResult<Vec<Message>> },
    /// Страница уже загруженного участка — сверить его после обрыва (`req` — `Refresh::req`).
    Refresh { channel: i64, generation: u64, req: u64, res: ApiResult<Vec<Message>> },
    Server(ServerEvent),
    Disconnected { reason: String, fatal: bool },
    /// Картинка вложения; для анимированного GIF — ещё и его байты (кадры декодируются по требованию).
    /// `req` — номер загрузки (см. `Img::Loading`).
    Image { id: i64, req: u64, res: Result<LoadedImage, String> },
    /// Кадры анимированного GIF в размере показа.
    Anim { key: String, res: Result<(Vec<ColorImage>, Vec<u32>), String> },
    Attach { channel: i64, generation: u64, res: Vec<Result<Prepared, String>> },
    Notice(String),
    /// Ответ на правку сообщения.
    /// `req` — `Editing::req`.
    Edited { channel: i64, generation: u64, mid: i64, req: u64, res: ApiResult<Message> },
    /// Ответ на запрос страницы уже разобран; `conn` — номер подключения, при котором она запрошена.
    PageDone { channel: i64, conn: u64 },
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
    reply: Option<ReplyOut>,
    /// Исходное сообщение удалено (`reply_gone`): повторять бесполезно, можно отправить без ответа.
    gone: bool,
}

/// На что отвечает отправляемое сообщение.
#[derive(Clone)]
struct ReplyOut {
    id: i64,
    /// Имя для показа, пока сообщение отправляется.
    name: String,
    ping: bool,
}

/// На что отвечает черновик.
struct ReplyDraft {
    id: i64,
    author: Author,
    /// Уведомить автора (переключатель «@»).
    ping: bool,
    /// Исходное сообщение удалили, пока писали ответ.
    deleted: bool,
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
    /// Куда поставить прокрутку, и сколько раз её уже поправили.
    /// Идёт дочитка после обрыва: лента непрерывна только до этого сообщения, дальше возможен пропуск. None — пропусков нет.
    solid: Option<i64>,
    /// Номер последней дочитки.
    sync: u64,
    place: Option<Place>,
    place_tries: u8,
    /// Прокрутка внизу: лента следует за новыми сообщениями.
    at_bottom: bool,
    /// Верхняя видимая строка: id и её низ относительно верха ленты.
    visible: Option<(i64, f32)>,
}

impl Log {
    fn put(&mut self, place: Place) {
        self.place = Some(place);
        self.place_tries = 0;
        self.scroll_to_bottom = false;
        self.prepended_from = None;
    }

    /// Убрать всё, что старше `id`.
    fn cut_before(&mut self, id: i64) -> Vec<Message> {
        let old: Vec<Message> = self.msgs.drain(..self.msgs.partition_point(|m| m.id < id)).collect();
        for m in &old {
            self.heights.remove(&m.id);
        }
        old
    }

    /// Список сейчас изменится сверху: верхняя видимая строка должна остаться на месте. Считаем от её низа: шапка
    /// и дата над ней могут появиться или пропасть.
    fn hold(&mut self) {
        if let (None, Some((id, y))) = (self.place, self.visible) {
            self.put(Place::Keep { id, y });
        }
    }
}

/// Куда поставить прокрутку ленты.
#[derive(Clone, Copy, Debug)]
enum Place {
    /// Сообщение по центру (переход к нему).
    Center(i64),
    /// Низ строки `id` остаётся на высоте `y` от верха ленты.
    Keep { id: i64, y: f32 },
}

/// Окно: участок истории вокруг цели перехода, отдельно от основной ленты (см. `chat_window`).
struct Win {
    channel: i64,
    /// Номер окна: ответы на запросы прежних окон не подходят.
    req: u64,
    log: Log,
    loading_newer: bool,
    newer_error: Option<String>,
    /// Последние сообщения обновлены: следующая страница новее окна покажет, есть ли пропуск.
    tail: bool,
}

impl Win {
    /// Можно ли догрузить эту сторону. После ошибки — только по «Повторить».
    fn wants(&self, side: Side) -> bool {
        !self.log.msgs.is_empty()
            && match side {
                Side::Older => !self.log.reached_start && !self.log.loading_older && self.log.error.is_none(),
                Side::Newer => !self.loading_newer && self.newer_error.is_none(),
            }
    }
}

/// Запрошенный переход к сообщению, которого нет на экране.
struct Jump {
    req: u64,
    channel: i64,
    id: i64,
}

/// Сколько секунд гаснет подсветка сообщения, к которому перешли.
const FLASH_SECS: f32 = 2.0;
/// Ближе этого к концу прокрутки лента считается внизу.
const BOTTOM_EPS: f32 = 4.0;
/// Пустое место внизу ленты под кнопкой «К последним сообщениям» (40 px и отступ 12 px).
const LATEST_ROOM: f32 = 64.0;
/// Сколько раз подряд поправлять прокрутку к `Place`.
const PLACE_TRIES: u8 = 4;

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
    quote: bool,
    editing: bool,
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
    reply: Option<ReplyDraft>,
}

/// Почему ответ из черновика сейчас нельзя отправить.
fn reply_block(d: &Draft, rights: &ChatRights) -> Option<&'static str> {
    let reply = d.reply.as_ref()?;
    if reply.deleted {
        Some("Сообщение удалено — ответить нельзя")
    } else if !rights.history {
        Some("Нет доступа к истории — ответить нельзя")
    } else {
        None
    }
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

/// Что известно об изменениях сообщений канала.
#[derive(Default)]
struct Known {
    deleted: HashSet<i64>,
    /// Последняя правка: текст и её время.
    edits: HashMap<i64, (String, i64)>,
}

impl Known {
    /// Убрать удалённые сообщения, поставить новый текст; доступные цитаты — так же («недоступно» не меняется).
    fn apply(&self, msgs: &mut Vec<Message>) {
        msgs.retain(|m| !self.deleted.contains(&m.id));
        for m in msgs {
            if let Some((text, at)) = self.edits.get(&m.id)
                && m.edited_at < Some(*at)
            {
                m.content = text.clone();
                m.edited_at = Some(*at);
            }
            let Some(orig) = m.reply_to.filter(|_| m.quote.is_some()) else { continue };
            if self.deleted.contains(&orig) {
                m.quote = Some(ReplyQuote::Deleted);
            } else if let Some(ReplyQuote::Message { kind, text, edited_at, .. }) = &mut m.quote
                && let Some((new, at)) = self.edits.get(&orig)
                && *edited_at < Some(*at)
            {
                (*kind, *text) = proto::quote_text(new);
                *edited_at = Some(*at);
            }
        }
    }
}

/// Правка своего сообщения прямо в ленте (одна на весь чат).
struct Editing {
    channel: i64,
    id: i64,
    text: String,
    /// Текст до правки.
    original: String,
    error: Option<String>,
    saving: bool,
    /// Номер последнего сохранения: ответы прежних не подходят.
    req: u64,
    /// Поставить фокус в поле и показать его целиком.
    focus: bool,
}

impl Editing {
    /// Сообщение изменили с другого ПК: нетронутая правка показывает новый текст, набранное остаётся.
    fn update(&mut self, text: &str) {
        if !self.saving && self.text == self.original {
            self.text = text.to_string();
            self.original = text.to_string();
        }
    }
}

/// Забрать нажатие без модификаторов. Смотрит на само нажатие: `consume_key` пропускает лишние Shift и Alt, а
/// `InputState::modifiers` — состояние на конец кадра, когда Shift уже могли отпустить.
fn take_plain_key(i: &mut egui::InputState, key: Key) -> bool {
    let before = i.events.len();
    i.events.retain(|e| !matches!(e, egui::Event::Key { key: k, pressed: true, modifiers, .. } if *k == key && modifiers.is_none()));
    i.events.len() != before
}

/// Сверка загруженного с сервером после обрыва: пока связи не было, сообщения могли удалить или изменить.
struct Refresh {
    req: u64,
    /// Поколение канала в начале сверки: сменилось — ответы не подойдут, и сверку надо начать заново.
    generation: u64,
    /// Загруженные участки (первый и последний id). Сверяется последний в списке, от новых сообщений к старым.
    ranges: Vec<(i64, i64)>,
    /// Реакции этих сообщений изменились уже во время сверки: в странице они могут быть старыми.
    reacted: HashSet<i64>,
}

/// Отдельный счётчик на каждое подключение. После reset старые отправители
/// не могут изменить длину новой очереди, даже если ещё завершают запрос.
#[derive(Clone)]
struct EventSender {
    tx: std_mpsc::Sender<Ev>,
    pending: Arc<AtomicUsize>,
}

impl EventSender {
    fn channel() -> (Self, std_mpsc::Receiver<Ev>) {
        let (tx, rx) = std_mpsc::channel();
        let pending = Arc::new(AtomicUsize::new(0));
        #[cfg(feature = "diag")]
        crate::diag_mem::watch_chat_queue(&pending);
        (Self { tx, pending }, rx)
    }

    fn send(&self, ev: Ev) -> Result<(), ()> {
        // Получатель может забрать событие до возврата из send.
        self.pending.fetch_add(1, Ordering::Relaxed);
        self.tx.send(ev).map_err(|_| {
            self.pending.fetch_sub(1, Ordering::Relaxed);
        })
    }
}

pub struct Chat {
    pub(crate) spoilers: crate::markup_ui::Spoilers,
    rt: tokio::runtime::Handle,
    ctx: egui::Context,
    api: Api,
    tx: EventSender,
    rx: std_mpsc::Receiver<Ev>,
    /// Готовые картинки из запросов, начатых до сворачивания. Загружаем в egui только в UI.
    deferred_images: VecDeque<Ev>,
    logs: HashMap<i64, Log>,
    drafts: HashMap<i64, Draft>,
    /// Каналы без права читать историю (`Model::live_only`).
    live_only: HashSet<i64>,
    /// Ранние сообщения по каналам: раскладки ещё не загружены, и неизвестно, какие каналы без истории (до `end_early`).
    early: Option<HashMap<i64, Vec<Message>>>,
    /// Удаления и правки по каналам: запоздавший ответ не вернёт ни сообщение, ни старый текст, ни цитату.
    known: HashMap<i64, Known>,
    editing: Option<Editing>,
    /// Незаконченные правки других сообщений: текст не теряется, пока их не откроют снова.
    parked: HashMap<i64, Editing>,
    /// Номер последнего сохранения правки.
    edit_req: u64,
    /// Номер подключения к потоку событий (растёт и при Resync): старые ответы могли устареть.
    conn: u64,
    /// Поверх чата открыто окно: клавиши — ему.
    modal: bool,
    refreshes: HashMap<i64, Refresh>,
    /// Номер последней сверки.
    refresh_req: u64,
    /// Каналы, которые надо сверить, когда их откроют.
    stale: HashSet<i64>,
    window: Option<Win>,
    jump: Option<Jump>,
    /// Номер последнего перехода или окна.
    jump_req: u64,
    /// «Старое место»: после перехода в этом канале человек ещё не вернулся к последним сообщениям.
    away: Option<i64>,
    /// Подсветка сообщения, к которому перешли: id и время начала.
    flash: Option<(i64, f64)>,
    /// В начале кадра где-то в приложении было открыто меню или карточка: Esc — им.
    overlay: bool,
    /// Поле ввода заберёт следующее Esc: номер кадра, в котором это было так.
    takes_esc: Option<u64>,
    /// Область прокрутки ленты (для проверок).
    #[cfg(test)]
    feed_id: Option<Id>,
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
    /// Отладка: строка, у которой показаны кнопки, как при наведении.
    #[cfg(debug_assertions)]
    hover_row: Option<i64>,
}

impl Chat {
    pub fn new(rt: tokio::runtime::Handle, ctx: egui::Context, api: Api) -> Self {
        let gif_picker = crate::gif_picker::GifPicker::new(rt.clone(), ctx.clone(), api.clone());
        let (tx, rx) = EventSender::channel();
        Self {
            rt,
            ctx,
            api,
            tx,
            rx,
            deferred_images: VecDeque::new(),
            logs: HashMap::new(),
            spoilers: Default::default(),
            drafts: HashMap::new(),
            live_only: HashSet::new(),
            early: Some(HashMap::new()),
            known: HashMap::new(),
            editing: None,
            parked: HashMap::new(),
            edit_req: 0,
            conn: 0,
            modal: false,
            refreshes: HashMap::new(),
            refresh_req: 0,
            stale: HashSet::new(),
            window: None,
            jump: None,
            jump_req: 0,
            away: None,
            flash: None,
            overlay: false,
            takes_esc: None,
            #[cfg(test)]
            feed_id: None,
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
            #[cfg(debug_assertions)]
            hover_row: None,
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
            // ответы: reply (на последнее чужое) | ping («@» вкл/выкл) | gone (цель удалили) | failgone (ответ не отправлен) |
            // jump:<id> (сообщение ленты) | window:<id> (готовое окно вокруг id, без сети) | hover:<id> (кнопки строки)
            ("reply", _) => {
                let me = self.me_id;
                if let Some(m) = self.logs.get(&channel).and_then(|l| l.msgs.iter().rev().find(|m| m.author.id != me)).cloned() {
                    self.start_reply(channel, &m);
                }
            }
            ("ping", _) => {
                if let Some(r) = self.drafts.get_mut(&channel).and_then(|d| d.reply.as_mut()) {
                    r.ping = !r.ping;
                }
            }
            ("gone", _) => {
                if let Some(r) = self.drafts.get_mut(&channel).and_then(|d| d.reply.as_mut()) {
                    r.deleted = true;
                }
            }
            ("failgone", _) => {
                let reply = Some(ReplyOut { id: 1, name: "mayuri".into(), ping: true });
                let state = OutState::Failed("Исходное сообщение удалено".into());
                let content = "Я в деле, буду к девяти".into();
                let out = Outgoing { local: self.next_local, content, sticker: None, images: Vec::new(), gif: None, state, reply, gone: true };
                self.next_local += 1;
                self.logs.entry(channel).or_default().outbox.push(out);
                self.return_to_latest(channel);
            }
            ("jump", id) => self.jump_to(channel, id.parse().unwrap_or(0)),
            ("window", id) => {
                let id: i64 = id.parse().unwrap_or(0);
                let sample = self.logs.get(&channel).map(|l| l.msgs.clone()).unwrap_or_default();
                // старше цели меньше половины страницы (начало истории), новее — больше: сеть не нужна
                let list = (id - 10..id + 45).zip(sample.iter().cycle()).map(|(id, m)| Message { id, created_at: m.created_at - 86_400 * 9, ..m.clone() }).collect();
                self.on_around(Jump { req: 0, channel, id }, Ok(list));
            }
            // правка: edit (последнее своё) | saveedit:<текст> | editfail (не сохранилось) | edited:<id> (пометка «(изменено)»)
            ("edit", _) => {
                let last = self.logs.get(&channel).and_then(|l| l.msgs.iter().rev().find(|m| self.can_edit(m))).cloned();
                if let Some(m) = last {
                    self.start_edit(channel, &m);
                }
            }
            ("saveedit", text) => {
                if let Some(e) = &mut self.editing {
                    e.text = text.to_string();
                }
                self.save_edit();
            }
            ("editfail", _) => {
                if let Some(e) = &mut self.editing {
                    e.error = Some("Нет связи с сервером".into());
                }
            }
            ("edited", id) => {
                let id = id.parse().unwrap_or(0);
                if let Some(text) = self.message(channel, id).map(|m| m.content.clone()) {
                    self.on_edited(channel, id, &text, chrono::Utc::now().timestamp());
                }
            }
            ("hover", id) => self.hover_row = id.parse().ok(),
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
        let (tx, rx) = EventSender::channel();
        self.tx = tx;
        self.rx = rx;
        self.deferred_images.clear();
        self.logs.clear();
        self.spoilers = Default::default();
        self.drafts.clear();
        self.live_only.clear();
        self.early = Some(HashMap::new());
        self.known.clear();
        self.editing = None;
        self.parked.clear();
        self.refreshes.clear();
        self.stale.clear();
        self.window = None;
        self.jump = None;
        self.away = None;
        self.flash = None;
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

    /// Запросить страницу истории; после ответа — `Ev::PageDone`.
    fn spawn_page<T: Send + 'static>(
        &self,
        channel: i64,
        fut: impl std::future::Future<Output = T> + Send + 'static,
        wrap: impl FnOnce(T) -> Ev + Send + 'static,
    ) {
        let (tx, ctx, conn) = (self.tx.clone(), self.ctx.clone(), self.conn);
        self.rt.spawn(async move {
            let r = fut.await;
            let _ = tx.send(wrap(r));
            let _ = tx.send(Ev::PageDone { channel, conn });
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
            // не от последнего: после обрыва новое сообщение могло прийти раньше пропущенных
            Mode::After(_) => (None, log.solid.or(log.msgs.last().map(|m| m.id))),
        };
        if mode == Mode::Older {
            log.loading_older = true;
        } else {
            log.loading = true;
        }
        let api = self.api.clone();
        self.spawn_page(channel, async move { api.messages(channel, before, after).await }, move |res| Ev::History { channel, generation, mode, res });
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
        // только при переходе в канал: после сбоя сверка не повторяется каждый кадр
        let switched = self.shown != Some(channel);
        if let Some(old) = self.shown.replace(channel)
            && old != channel
        {
            self.leave_old_place(old);
            self.msg_menu = None;
            self.react_menu = None;
            self.react_picker = None;
        }
        if switched && self.stale.contains(&channel) {
            self.start_refresh(channel);
        }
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
        self.leave_old_place(channel);
        *self.generations.entry(channel).or_default() += 1;
        self.known.remove(&channel);
        self.editing.take_if(|e| e.channel == channel);
        self.parked.retain(|_, e| e.channel != channel);
        self.refreshes.remove(&channel);
        self.stale.remove(&channel);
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

    // ------------------------------------------------------------ переход к сообщению и окно

    /// Открыть сообщение канала: прокрутить к нему, а если его нет на экране — загрузить участок вокруг него.
    /// Действует только последний переход; пока ответа нет, видна прежняя лента.
    pub fn jump_to(&mut self, channel: i64, id: i64) {
        if self.live_only.contains(&channel) {
            return;
        }
        self.jump = None;
        let has = |log: &Log| log.msgs.binary_search_by_key(&id, |m| m.id).is_ok();
        if let Some(w) = self.window.as_mut().filter(|w| w.channel == channel && has(&w.log)) {
            w.log.put(Place::Center(id));
        } else if self.logs.get(&channel).is_some_and(has) {
            self.close_window(channel);
            self.logs.entry(channel).or_default().put(Place::Center(id));
            // лента окажется внизу — режим выключится сам
            self.away = Some(channel);
        } else {
            self.jump_req += 1;
            let (req, generation, api) = (self.jump_req, self.generation(channel), self.api.clone());
            self.jump = Some(Jump { req, channel, id });
            self.spawn_page(channel, async move { api.messages_around(channel, id).await }, move |res| Ev::Around { channel, generation, req, res });
        }
    }

    /// Вернуться к последним сообщениям.
    fn return_to_latest(&mut self, channel: i64) {
        self.leave_old_place(channel);
        self.logs.entry(channel).or_default().scroll_to_bottom = true;
    }

    /// Открыты ли меню или карточка вне чата. Вызывать в начале кадра, до всех панелей: меню панели, которая рисуется раньше
    /// чата, к его очереди уже закрылось бы тем же нажатием Esc.
    pub fn set_overlay(&mut self, open: bool) {
        self.overlay = open;
    }

    /// Следующее Esc заберёт поле ввода (отмена ответа или подсказка). Спрашивает тот, кто обрабатывает Esc раньше чата.
    pub fn takes_escape(&self) -> bool {
        // чат мог с тех пор не рисоваться (полный экран, другая вкладка)
        !self.overlay && self.takes_esc.is_some_and(|frame| frame + 1 >= self.ctx.cumulative_frame_nr())
    }

    /// Нажали на уведомление: если в канале открыто старое место, показать новое сообщение.
    pub fn show_latest(&mut self, channel: i64) {
        if self.is_away(channel) {
            self.return_to_latest(channel);
        }
    }

    /// Человек после перехода смотрит старое место канала: новые сообщения он не видит.
    pub fn is_away(&self, channel: i64) -> bool {
        self.away == Some(channel)
    }

    /// Закрыть окно, закончить режим «старое место» и забыть незаконченный переход.
    fn leave_old_place(&mut self, channel: i64) {
        self.jump.take_if(|j| j.channel == channel);
        self.away.take_if(|ch| *ch == channel);
        if let Some(log) = self.logs.get_mut(&channel) {
            log.place = None;
        }
        self.close_window(channel);
    }

    /// Закрыть окно без слияния: того, что было только в нём, на экране больше нет.
    fn close_window(&mut self, channel: i64) {
        let Some(mut w) = self.window.take_if(|w| w.channel == channel) else { return };
        if let Some(main) = self.logs.get(&channel) {
            w.log.msgs.retain(|m| main.msgs.binary_search_by_key(&m.id, |x| x.id).is_err());
        }
        self.forget_messages(&w.log.msgs);
        self.drop_attachments(w.log.deleted_attachments);
    }

    /// То, что сейчас на экране: окно или основная лента.
    fn feed(&mut self, channel: i64) -> &mut Log {
        match &mut self.window {
            Some(w) if w.channel == channel => &mut w.log,
            _ => self.logs.entry(channel).or_default(),
        }
    }

    /// Загруженное сообщение — из окна или основной ленты.
    fn message(&self, channel: i64, id: i64) -> Option<&Message> {
        let window = self.window.as_ref().filter(|w| w.channel == channel).map(|w| &w.log);
        window.into_iter().chain(self.logs.get(&channel)).find_map(|l| l.msgs.iter().find(|m| m.id == id))
    }

    /// Изменить сообщение везде, где оно загружено (окно и основная лента).
    fn update_message(&mut self, channel: i64, id: i64, f: impl Fn(&mut Message)) {
        let window = self.window.as_mut().filter(|w| w.channel == channel).map(|w| &mut w.log);
        for log in window.into_iter().chain(self.logs.get_mut(&channel)) {
            log.msgs.iter_mut().filter(|m| m.id == id).for_each(&f);
        }
    }

    fn on_around(&mut self, jump: Jump, res: ApiResult<Vec<Message>>) {
        let Jump { channel, id, .. } = jump;
        let (list, (start, end)) = match res {
            Ok(mut list) => {
                let at = edges(&list, id, limits::HISTORY_PAGE as usize / 2);
                self.apply_known(channel, &mut list);
                (list, at)
            }
            Err(e) if e.code == "not_found" => (Vec::new(), (false, false)),
            Err(_) => {
                self.notice = Some(("Не удалось открыть сообщение".into(), self.ctx.input(|i| i.time)));
                return;
            }
        };
        if !list.iter().any(|m| m.id == id) {
            self.notice = Some(("Сообщение не найдено".into(), self.ctx.input(|i| i.time)));
            return;
        }
        self.close_window(channel);
        let mut log = Log { msgs: list, loaded: true, reached_start: start, ..Default::default() };
        log.put(Place::Center(id));
        self.jump_req += 1;
        self.window = Some(Win { channel, req: self.jump_req, log, loading_newer: false, newer_error: None, tail: false });
        self.away = Some(channel);
        self.join_window(Some(!end));
    }

    /// Загрузить страницу окна с этой стороны.
    fn fetch_window(&mut self, side: Side) {
        let Some(w) = &mut self.window else { return };
        let (before, after) = match side {
            Side::Older => {
                w.log.loading_older = true;
                w.log.error = None;
                (w.log.msgs.first().map(|m| m.id), None)
            }
            Side::Newer => {
                w.loading_newer = true;
                w.newer_error = None;
                (None, w.log.msgs.last().map(|m| m.id))
            }
        };
        let (channel, req, api) = (w.channel, w.req, self.api.clone());
        let generation = self.generation(channel);
        self.spawn_page(channel, async move { api.messages(channel, before, after).await }, move |res| Ev::WinPage { channel, generation, req, side, res });
    }

    /// Открыто ли ещё то окно, для которого пришёл ответ.
    fn window_waits(&self, channel: i64, generation: u64, req: u64) -> bool {
        generation == self.generation(channel) && self.window.as_ref().is_some_and(|w| w.channel == channel && w.req == req)
    }

    fn on_window_page(&mut self, channel: i64, side: Side, res: ApiResult<Vec<Message>>) {
        // край истории — по ответу сервера, пока из него ничего не убрано
        let page = res.map(|mut list| {
            let full = list.len() >= limits::HISTORY_PAGE as usize;
            self.apply_known(channel, &mut list);
            (list, full)
        });
        let Some(w) = &mut self.window else { return };
        match side {
            Side::Older => w.log.loading_older = false,
            Side::Newer => w.loading_newer = false,
        }
        match (page, side) {
            (Ok((list, full)), Side::Older) => {
                w.log.reached_start = !full;
                w.log.hold();
                merge(&mut w.log.msgs, list);
            }
            (Ok((list, full)), Side::Newer) => {
                merge(&mut w.log.msgs, list);
                self.join_window(Some(full));
            }
            (Err(e), Side::Older) => w.log.error = Some(err_text(&e)),
            (Err(e), Side::Newer) => {
                w.newer_error = Some(err_text(&e));
                w.tail = false;
            }
        }
    }

    /// Слить окно с основной лентой, если между ними точно нет пропуска. `full` — см. `chat_window::join`.
    fn join_window(&mut self, full: Option<bool>) {
        let Some(w) = &mut self.window else { return };
        let channel = w.channel;
        let (main, solid) = self.logs.get(&channel).map_or((&[][..], None), |l| (&l.msgs, l.solid));
        match join(&w.log.msgs, main, solid.unwrap_or(i64::MAX), full, w.tail) {
            Join::Merge => self.merge_window(),
            Join::Keep => w.tail = false,
            Join::CheckTail => {
                w.loading_newer = true;
                let (req, api) = (w.req, self.api.clone());
                let generation = self.generation(channel);
                self.spawn_page(channel, async move { api.messages(channel, None, None).await }, move |res| Ev::WinLatest { channel, generation, req, res });
                if let Some(w) = &mut self.window {
                    w.tail = true;
                }
            }
        }
    }

    /// Проверка хвоста: последние сообщения получены — обновить ленту и ещё раз загрузить всё, что новее окна.
    fn on_window_latest(&mut self, channel: i64, res: ApiResult<Vec<Message>>) {
        let mut list = match res {
            Ok(list) => list,
            Err(e) => {
                if let Some(w) = &mut self.window {
                    w.loading_newer = false;
                    w.newer_error = Some(err_text(&e));
                    w.tail = false;
                }
                return;
            }
        };
        let full = list.len() >= limits::HISTORY_PAGE as usize;
        let first = list.first().map(|m| m.id);
        self.apply_known(channel, &mut list);
        let solid = self.logs.get(&channel).and_then(|l| l.solid.or(l.msgs.last().map(|m| m.id)));
        match (first, solid) {
            // страница целиком новее непрерывной части: между ними может быть пропуск, а старое загрузится снова
            (Some(first), Some(solid)) if full && first > solid => self.restart_log(channel, first),
            _ => {}
        }
        // теперь лента непрерывна до самого конца, и дочитка после обрыва больше не нужна
        let main = self.logs.entry(channel).or_default();
        main.solid = None;
        main.sync += 1;
        main.loading = false;
        merge(&mut main.msgs, list);
        self.fetch_window(Side::Newer);
    }

    /// Основная лента начинается с `first`: более старое за возможным пропуском убрать (загрузится снова). Новое поколение
    /// отсекает ответы на прежние запросы: они вернули бы старую часть вместе с пропуском.
    fn restart_log(&mut self, channel: i64, first: i64) {
        *self.generations.entry(channel).or_default() += 1;
        self.jump.take_if(|j| j.channel == channel);
        if let Some(w) = self.window.as_mut().filter(|w| w.channel == channel) {
            w.log.loading_older = false;
        }
        let log = self.logs.entry(channel).or_default();
        let old = log.cut_before(first);
        log.reached_start = false;
        log.loading = false;
        log.loading_older = false;
        log.error = None;
        log.prepended_from = None;
        log.solid = None;
        self.forget_messages(&old);
    }

    /// Окно становится частью основной ленты; на экране ничего не сдвигается.
    fn merge_window(&mut self) {
        let Some(Win { channel, log: mut win, .. }) = self.window.take() else { return };
        win.hold();
        if let (Some(first), Some(solid)) = (win.msgs.first().map(|m| m.id), self.logs.get(&channel).and_then(|l| l.solid))
            && first > solid
        {
            self.restart_log(channel, first); // окно дошло до конца истории, а непрерывная часть ленты осталась до пропуска
        }
        let main = self.logs.entry(channel).or_default();
        if main.msgs.first().is_none_or(|m| win.msgs.first().is_some_and(|f| f.id < m.id)) {
            main.reached_start = win.reached_start;
        }
        if let Some(place) = win.place {
            main.put(place);
        }
        main.heights.extend(win.heights);
        main.deleted_attachments.extend(win.deleted_attachments);
        merge(&mut main.msgs, win.msgs);
    }

    /// Новое сообщение — в загруженную ленту. Неоткрытый канал его не хранит (загрузит при открытии), а канал без
    /// истории — до `LIVE_MAX` последних: больше их взять неоткуда. Пока раскладки не загружены, такие каналы ещё
    /// неизвестны, поэтому сообщения откладываются отдельно от лент: ЛС и обычные каналы это не затрагивает.
    fn store(&mut self, message: Message) {
        let channel = message.channel_id;
        let mut list = vec![message];
        self.apply_known(channel, &mut list);
        let Some(message) = list.pop() else { return };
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

    /// Применить известные удаления и правки к только что полученным сообщениям.
    fn apply_known(&self, channel: i64, list: &mut Vec<Message>) {
        if let Some(known) = self.known.get(&channel) {
            known.apply(list);
        }
    }

    /// Текст сообщения изменили (пришло событие или ответ на мою правку): обновить его и цитаты везде, где они есть.
    fn on_edited(&mut self, channel: i64, mid: i64, text: &str, at: i64) {
        let known = self.known.entry(channel).or_default();
        if known.edits.get(&mid).is_some_and(|(_, old)| *old >= at) {
            return;
        }
        known.edits.insert(mid, (text.to_string(), at));
        if let Some(e) = self.editing.as_mut().filter(|e| e.id == mid) {
            e.update(text);
        }
        if let Some(list) = self.early.as_mut().and_then(|e| e.get_mut(&channel)) {
            known.apply(list);
        }
        let window = self.window.as_mut().filter(|w| w.channel == channel).map(|w| &mut w.log);
        for log in window.into_iter().chain(self.logs.get_mut(&channel)) {
            known.apply(&mut log.msgs);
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

    pub fn pending_events(&self) -> usize {
        self.tx.pending.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn next_event(&mut self) -> Option<ServerEvent> {
        let mut remaining = usize::MAX;
        self.next_event_budgeted(&mut remaining)
    }

    pub fn next_event_budgeted(&mut self, remaining: &mut usize) -> Option<ServerEvent> {
        self.poll_event(remaining, true)
    }

    pub fn next_event_logic(&mut self, remaining: &mut usize) -> Option<ServerEvent> {
        self.poll_event(remaining, false)
    }

    /// События сервера и ответы обрабатываются по порядку, с общим бюджетом на тик.
    /// Без UI откладываем только загрузки текстур. При возврате они проходят те же
    /// проверки запроса и поколения, что и при обычной доставке.
    fn poll_event(&mut self, remaining: &mut usize, allow_textures: bool) -> Option<ServerEvent> {
        loop {
            // после каждого ответа и события: любое могло начать ленту заново
            self.restart_refreshes();
            if *remaining == 0 {
                let waiting = if allow_textures { 0 } else { self.deferred_images.len() };
                if self.pending_events() > waiting {
                    self.ctx.request_repaint();
                }
                break;
            }
            let ev = if allow_textures && let Some(ev) = self.deferred_images.pop_front() {
                ev
            } else {
                let Ok(ev) = self.rx.try_recv() else { break };
                ev
            };
            *remaining -= 1;
            if !allow_textures && matches!(ev, Ev::Image { .. } | Ev::Anim { .. } | Ev::Attach { .. }) {
                self.deferred_images.push_back(ev);
                continue;
            }
            self.tx.pending.fetch_sub(1, Ordering::Relaxed);
            match ev {
                Ev::History { channel, generation, mode, res } => {
                    if generation == self.generation(channel) {
                        self.on_history(channel, mode, res);
                    }
                }
                Ev::Around { channel, generation, req, res } => {
                    if generation == self.generation(channel)
                        && let Some(jump) = self.jump.take_if(|j| j.req == req)
                    {
                        self.on_around(jump, res);
                    }
                }
                Ev::WinPage { channel, generation, req, side, res } => {
                    if self.window_waits(channel, generation, req) {
                        self.on_window_page(channel, side, res);
                    }
                }
                Ev::WinLatest { channel, generation, req, res } => {
                    if self.window_waits(channel, generation, req) {
                        self.on_window_latest(channel, res);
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
                            if msg.reply_to.is_none() && log.outbox.iter().any(|o| o.local == local && o.reply.is_some()) {
                                let text = "Сервер не поддерживает ответы, сообщение отправлено без цитаты";
                                self.notice = Some((text.into(), self.ctx.input(|i| i.time)));
                            }
                            log.outbox.retain(|o| o.local != local);
                            if current {
                                let mut list = vec![msg];
                                if let Some(known) = self.known.get(&channel) {
                                    known.apply(&mut list);
                                }
                                merge(&mut log.msgs, list);
                                // после отправки успели перейти к старому сообщению — не уводить
                                log.scroll_to_bottom |= self.away != Some(channel);
                                self.trim_live(channel);
                            }
                        }
                        Err(e) => {
                            if let Some(o) = log.outbox.iter_mut().find(|o| o.local == local) {
                                o.gone = o.reply.is_some() && e.code == "reply_gone";
                                o.state = OutState::Failed(if o.gone { "Исходное сообщение удалено".into() } else { err_text(&e) });
                            }
                        }
                    }
                }
                Ev::Refresh { channel, generation, req, res } => {
                    if generation == self.generation(channel) && self.refreshes.get(&channel).is_some_and(|r| r.req == req) {
                        self.on_refresh(channel, res);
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
                Ev::PageDone { channel, conn } => {
                    // страницу прочитали до переподключения: пропущенных изменений в ней может не быть
                    if conn != self.conn && !self.live_only.contains(&channel) {
                        self.refresh_again(channel);
                    }
                }
                Ev::Edited { channel, generation, mid, req, res } => {
                    let saved = |e: &Editing| e.id == mid && e.req == req && e.saving;
                    // человек уже пишет дальше (сообщение или в другом поле) — фокус не забирать
                    let composer = Id::new(("composer", channel));
                    let idle = self.drafts.get(&channel).is_none_or(|d| d.text.is_empty() && d.images.is_empty() && d.reply.is_none())
                        && self.ctx.memory(|m| m.focused().is_none_or(|f| f == composer));
                    let shown = self.editing.as_ref().is_some_and(saved);
                    let (error, mut failed) = (res.as_ref().err().map(err_text), false);
                    let mine = self.editing.iter_mut().chain(self.parked.values_mut()).find(|e| saved(e));
                    match res {
                        Ok(m) => {
                            self.editing.take_if(|e| saved(e));
                            self.parked.retain(|_, e| !saved(e));
                            if let Some(at) = m.edited_at.filter(|_| generation == self.generation(channel)) {
                                self.on_edited(channel, mid, &m.content, at);
                            }
                        }
                        Err(e) => match mine {
                            Some(edit) => {
                                edit.saving = false;
                                edit.error = Some(err_text(&e));
                                edit.focus = shown && idle;
                                failed = !edit.focus;
                            }
                            None => failed = true,
                        },
                    }
                    // поля правки на экране может и не быть
                    if let Some(text) = error.filter(|_| failed) {
                        self.notice = Some((format!("Не удалось изменить сообщение: {text}"), self.ctx.input(|i| i.time)));
                    }
                }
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
        if matches!(mode, Mode::After(sync) if sync != log.sync) {
            return; // началась новая дочитка, ждём её ответа
        }
        match mode {
            Mode::Older => log.loading_older = false,
            _ => log.loading = false,
        }
        let mut list = match res {
            Ok(l) => l,
            Err(e) => {
                log.error = Some(err_text(&e));
                return;
            }
        };
        log.error = None;
        let more = full_page(&list);
        // края страницы — по ответу сервера, пока из него ничего не убрано
        let (first, last) = (list.first().map(|m| m.id), list.last().map(|m| m.id));
        if let Some(known) = self.known.get(&channel) {
            known.apply(&mut list);
        }
        match mode {
            Mode::Latest => {
                log.loaded = true;
                log.reached_start = !more;
                log.solid = None;
                // до полной страницы может быть пропуск: более старое (отправленное до загрузки) загрузится снова
                let old = first.filter(|_| more).map(|id| log.cut_before(id)).unwrap_or_default();
                merge(&mut log.msgs, list);
                log.scroll_to_bottom = true;
                self.forget_messages(&old);
            }
            Mode::Older => {
                log.reached_start = !more;
                if !list.is_empty() {
                    log.prepended_from = Some(log.last_content_h);
                }
                merge(&mut log.msgs, list);
            }
            Mode::After(sync) => {
                merge(&mut log.msgs, list);
                log.solid = last.filter(|_| more);
                if more {
                    // пропущено больше страницы — дочитать
                    self.fetch(channel, Mode::After(sync));
                }
            }
        }
    }

    /// Событие, принятое приложением (`model::accept_event`).
    pub fn on_server(&mut self, e: &ServerEvent) {
        match e {
            ServerEvent::Hello | ServerEvent::Resync => {
                self.conn += 1;
                self.online = true;
                self.stream_error = None;
                // дочитать то, что могло прийти, пока потока не было
                let loaded: Vec<i64> = self.logs.iter().filter(|(id, l)| l.loaded && !self.live_only.contains(*id)).map(|(id, _)| *id).collect();
                for id in loaded {
                    self.refreshes.remove(&id);
                    self.stale.insert(id);
                    if self.shown == Some(id) {
                        self.start_refresh(id);
                    }
                    let log = self.logs.entry(id).or_default();
                    log.sync += 1;
                    // прежняя дочитка не закончилась — граница остаётся её
                    log.solid = log.solid.or(log.msgs.last().map(|m| m.id));
                    let mode = if log.solid.is_some() { Mode::After(log.sync) } else { Mode::Latest };
                    self.fetch(id, mode);
                }
            }
            ServerEvent::MessageCreated { message } => self.store(message.clone()),
            ServerEvent::MessageDeleted { channel_id, message_id } => self.remove_message(*channel_id, *message_id),
            ServerEvent::MessageEdited { channel_id, message_id, content, edited_at } => self.on_edited(*channel_id, *message_id, content, *edited_at),
            ServerEvent::ReactionsChanged { channel_id, message_id, reactions } => {
                if let Some(m) = self.early.as_mut().and_then(|e| e.get_mut(channel_id)?.iter_mut().find(|m| m.id == *message_id)) {
                    m.reactions = reactions.clone();
                }
                self.update_message(*channel_id, *message_id, |m| m.reactions = reactions.clone());
                if let Some(r) = self.refreshes.get_mut(channel_id) {
                    r.reacted.insert(*message_id);
                }
            }
            ServerEvent::UserUpdated { user } => self.users_in.push(user.clone()),
            ServerEvent::MemberUpserted { member, .. } => self.users_in.push(member.user.clone()),
            // серверы, каналы, голос — дело модели
            _ => {}
        }
    }

    // ------------------------------------------------------------ сверка после обрыва связи

    /// Сверить всё загруженное в канале: основную ленту и окно — каждое само по себе, между ними может быть пропуск.
    fn start_refresh(&mut self, channel: i64) {
        self.stale.remove(&channel);
        let window = self.window.as_ref().filter(|w| w.channel == channel).map(|w| &w.log);
        let logs = window.into_iter().chain(self.logs.get(&channel));
        let ranges: Vec<(i64, i64)> = logs.filter_map(|l| Some((l.msgs.first()?.id, l.msgs.last()?.id))).collect();
        if ranges.is_empty() {
            return;
        }
        self.refresh_req += 1;
        self.refreshes.insert(channel, Refresh { req: self.refresh_req, generation: self.generation(channel), ranges, reacted: HashSet::new() });
        self.fetch_refresh(channel);
    }

    /// Сверить канал заново: открытый — сразу, остальные — когда их откроют.
    fn refresh_again(&mut self, channel: i64) {
        self.refreshes.remove(&channel);
        if self.shown == Some(channel) {
            self.start_refresh(channel);
        } else if self.logs.contains_key(&channel) {
            self.stale.insert(channel);
        }
    }

    /// Начать заново сверки, которые оборвала смена поколения.
    fn restart_refreshes(&mut self) {
        let lost: Vec<i64> = self.refreshes.iter().filter(|(ch, r)| r.generation != self.generation(**ch)).map(|(ch, _)| *ch).collect();
        for channel in lost {
            self.refresh_again(channel);
        }
    }

    fn fetch_refresh(&self, channel: i64) {
        let Some(r) = self.refreshes.get(&channel) else { return };
        let Some((_, high)) = r.ranges.last().copied() else { return };
        let (req, generation, api) = (r.req, self.generation(channel), self.api.clone());
        self.spawn(async move { api.messages(channel, Some(high + 1), None).await }, move |res| Ev::Refresh { channel, generation, req, res });
    }

    /// Страница сервера против загруженного: чего в ней нет — удалено, остальное обновляется. Новое не добавляется,
    /// чтобы в ленте не появился пропуск.
    fn on_refresh(&mut self, channel: i64, res: ApiResult<Vec<Message>>) {
        let Some(mut r) = self.refreshes.remove(&channel) else { return };
        let Some((low, high)) = r.ranges.pop() else { return };
        let mut page = match res {
            Ok(page) => page,
            Err(_) => {
                // обычно снова пропала связь: сверим после переподключения или при следующем открытии
                self.stale.insert(channel);
                return;
            }
        };
        let Some(first) = page.first().map(|m| m.id) else {
            // всё удалено или отняли READ_HISTORY — по пустой странице не понять
            // Набранная правка остаётся: закроется, если сообщение и правда удалено или доступа нет.
            let (editing, parked) = (self.editing.take(), std::mem::take(&mut self.parked));
            self.reload_history(channel);
            (self.editing, self.parked) = (editing, parked);
            return;
        };
        // неполная страница дошла до начала истории
        let more = page.len() >= limits::HISTORY_PAGE as usize && first > low;
        let from = if more { first } else { low };
        let there: HashSet<i64> = page.iter().map(|m| m.id).collect();
        let window = self.window.as_ref().filter(|w| w.channel == channel).map(|w| &w.log);
        let loaded = window.into_iter().chain(self.logs.get(&channel)).flat_map(|l| l.msgs.iter().map(|m| m.id));
        let gone: HashSet<i64> = loaded.filter(|id| (from..=high).contains(id) && !there.contains(id)).collect();
        self.apply_known(channel, &mut page);
        // внизу лента и так остаётся внизу, а привязка к строке оторвала бы её от новых сообщений
        let away = self.away == Some(channel);
        let window = self.window.as_mut().filter(|w| w.channel == channel).map(|w| (&mut w.log, false));
        let main = self.logs.get_mut(&channel).map(|l| {
            let follows = !away && (l.at_bottom || l.scroll_to_bottom);
            (l, follows)
        });
        for (log, follows) in window.into_iter().chain(main) {
            let mut fresh = Vec::new();
            for m in &page {
                if let Ok(i) = log.msgs.binary_search_by_key(&m.id, |x| x.id) {
                    let reactions = if r.reacted.contains(&m.id) { &log.msgs[i].reactions } else { &m.reactions };
                    let m = Message { reactions: reactions.clone(), ..m.clone() };
                    if m != log.msgs[i] {
                        fresh.push(m);
                    }
                }
            }
            // изменится что-то выше видимого — лента не должна прыгнуть
            let changed = fresh.iter().map(|m| m.id).chain(log.msgs.iter().map(|m| m.id).filter(|id| gone.contains(id))).min();
            if !follows && log.visible.is_some_and(|(id, _)| changed.is_some_and(|c| c < id)) {
                log.hold();
            }
            merge(&mut log.msgs, fresh);
        }
        for id in gone {
            self.remove_message(channel, id);
        }
        if more {
            r.ranges.push((low, first - 1));
        }
        if !r.ranges.is_empty() {
            self.refreshes.insert(channel, r);
            self.fetch_refresh(channel);
        }
    }

    // ------------------------------------------------------------ отправка и вложения

    fn send(&mut self, channel: i64) {
        let d = self.drafts.entry(channel).or_default();
        let content = crate::emoji::expand_codes(d.text.trim());
        if (content.is_empty() && d.images.is_empty()) || reply_block(d, &self.rights).is_some() {
            return;
        }
        if content.chars().count() > limits::MESSAGE_MAX {
            d.error = Some(format!("Сообщение длиннее {} символов.", limits::MESSAGE_MAX));
            return;
        }
        let images = std::mem::take(&mut d.images);
        d.text.clear();
        d.error = None;
        let reply = self.take_reply(channel);
        let out = Outgoing { local: self.next_local, content, sticker: None, images, gif: None, state: OutState::Sending, reply, gone: false };
        self.next_local += 1;
        self.spawn_send(channel, &out);
        let log = self.logs.entry(channel).or_default();
        log.outbox.push(out);
        self.return_to_latest(channel);
    }

    /// Ответить на сообщение: цель — в черновик этого канала (прежняя заменяется, «@» снова включён).
    fn start_reply(&mut self, channel: i64, m: &Message) {
        // в ЛС и при ответе себе уведомлять отдельно некого
        let ping = self.in_server && m.author.id != self.me_id;
        self.drafts.entry(channel).or_default().reply = Some(ReplyDraft { id: m.id, author: m.author.clone(), ping, deleted: false });
    }

    fn cancel_reply(&mut self, channel: i64) {
        if let Some(d) = self.drafts.get_mut(&channel) {
            d.reply = None;
        }
    }

    /// Забрать цель для отправки: следующее сообщение — уже не ответ.
    fn take_reply(&mut self, channel: i64) -> Option<ReplyOut> {
        let r = self.drafts.get_mut(&channel)?.reply.take()?;
        Some(ReplyOut { id: r.id, name: r.author.display_name.unwrap_or(r.author.name), ping: r.ping })
    }

    fn reply_blocked(&self, channel: i64) -> bool {
        self.drafts.get(&channel).is_some_and(|d| reply_block(d, &self.rights).is_some())
    }

    /// Изменить можно только свой текст (стикер — нет) и только с правом писать.
    fn can_edit(&self, m: &Message) -> bool {
        m.author.id == self.me_id && m.sticker.is_none() && self.rights.send
    }

    /// Открыть правку сообщения в ленте. Набранное не теряется: эта же правка просто получает фокус, а незаконченная
    /// правка другого сообщения откладывается, пока его не откроют снова.
    fn start_edit(&mut self, channel: i64, m: &Message) {
        self.msg_menu = None;
        self.react_menu = None;
        self.react_picker = None;
        if let Some(e) = self.editing.as_mut().filter(|e| e.id == m.id) {
            e.update(&m.content);
            e.focus = !e.saving;
            return;
        }
        if let Some(old) = self.editing.take().filter(|e| e.saving || e.text != e.original) {
            self.parked.insert(old.id, old);
        }
        if let Some(mut e) = self.parked.remove(&m.id) {
            e.focus = !e.saving;
            self.editing = Some(e);
            return;
        }
        // курсор в конец; прежняя отмена (Ctrl+Z) этого поля не нужна
        let mut st = egui::text_edit::TextEditState::default();
        st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(m.content.chars().count()))));
        st.store(&self.ctx, Id::new(("edit", m.id)));
        self.editing = Some(Editing { channel, id: m.id, text: m.content.clone(), original: m.content.clone(), error: None, saving: false, req: 0, focus: true });
    }

    /// Сохранить правку. Текст прежний — просто закрыть; пустой без вложений — предложить удалить сообщение.
    fn save_edit(&mut self) {
        let Some((channel, mid)) = self.editing.as_ref().filter(|e| !e.saving).map(|e| (e.channel, e.id)) else { return };
        let Some(m) = self.message(channel, mid).cloned() else { return };
        let generation = self.generation(channel);
        let Some(e) = &mut self.editing else { return };
        let content = crate::emoji::expand_codes(e.text.trim());
        // нетронутое не отправлять: сообщение могли изменить с другого ПК
        if content == m.content || e.text == e.original {
            self.editing = None;
        } else if content.is_empty() && m.attachments.is_empty() {
            self.delete_confirm = Some((channel, mid, delete_preview(&m)));
        } else if content.chars().count() > limits::MESSAGE_MAX {
            e.error = Some(format!("Сообщение длиннее {} символов.", limits::MESSAGE_MAX));
        } else {
            self.edit_req += 1;
            let req = self.edit_req;
            (e.saving, e.req, e.error) = (true, req, None);
            let api = self.api.clone();
            self.spawn(async move { api.edit_message(mid, content).await }, move |res| Ev::Edited { channel, generation, mid, req, res });
        }
    }

    /// Исходное сообщение удалено: отправить то же самое обычным сообщением.
    fn send_without_reply(&mut self, channel: i64, local: u64) {
        if let Some(o) = self.logs.get_mut(&channel).and_then(|l| l.outbox.iter_mut().find(|o| o.local == local)) {
            o.reply = None;
            o.gone = false;
            self.retry(channel, local);
        }
    }

    fn spawn_send(&self, channel: i64, out: &Outgoing) {
        let api = self.api.clone();
        let content = out.content.clone();
        let sticker = out.sticker.clone();
        let files: Vec<(Arc<Vec<u8>>, String, bool)> = out.images.iter().map(|i| (i.bytes.clone(), i.name.clone(), i.thumb.is_none())).collect();
        let gif = out.gif.clone();
        let (reply_to, reply_ping) = out.reply.as_ref().map_or((None, false), |r| (Some(r.id), r.ping));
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
                api.send_message(channel, &SendMessageRequest { content, attachments, sticker, reply_to, reply_ping }).await
            },
            move |res| Ev::Sent { channel, generation, local, res },
        );
    }

    /// Отправить стикер (подпись — для старых клиентов).
    fn send_sticker(&mut self, channel: i64, id: &str) {
        if self.reply_blocked(channel) {
            return;
        }
        let reply = self.take_reply(channel);
        let out = Outgoing { local: self.next_local, content: crate::reactions::fallback(id), sticker: Some(id.to_string()), images: Vec::new(), gif: None, state: OutState::Sending, reply, gone: false };
        self.next_local += 1;
        self.spawn_send(channel, &out);
        let log = self.logs.entry(channel).or_default();
        log.outbox.push(out);
        self.return_to_latest(channel);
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
        let known = self.known.entry(channel).or_default();
        known.deleted.insert(mid);
        known.edits.remove(&mid);
        if let Some(r) = self.drafts.get_mut(&channel).and_then(|d| d.reply.as_mut()).filter(|r| r.id == mid) {
            r.deleted = true;
        }
        if let Some(list) = self.early.as_mut().and_then(|e| e.get_mut(&channel)) {
            known.apply(list);
        }
        let window = self.window.as_mut().filter(|w| w.channel == channel).map(|w| &mut w.log);
        for log in window.into_iter().chain(self.logs.get_mut(&channel)) {
            let deleted = log.msgs.iter().filter(|m| m.id == mid).flat_map(|m| m.attachments.iter().map(|a| a.id));
            log.deleted_attachments.extend(deleted);
            known.apply(&mut log.msgs);
            log.heights.remove(&mid);
        }
        if self.window.as_ref().is_some_and(|w| w.channel == channel && w.log.msgs.is_empty()) {
            self.leave_old_place(channel); // показывать в окне больше нечего
        }
        if self.msg_menu.is_some_and(|(id, _)| id == mid) {
            self.msg_menu = None;
        }
        if self.delete_confirm.as_ref().is_some_and(|(_, id, _)| *id == mid) {
            self.delete_confirm = None;
        }
        self.editing.take_if(|e| e.id == mid);
        self.parked.remove(&mid);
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
            // спросили из правки — вернуться в неё
            if let Some(e) = self.editing.as_mut().filter(|e| e.id == mid) {
                e.focus = true;
            }
        }
    }

    pub fn set_me(&mut self, id: i64) {
        self.me_id = id;
    }

    /// Своя реакция: сразу на экране, потом запрос (сервер пришлёт точный список событием).
    fn react(&mut self, channel: i64, mid: i64, name: String, on: bool) {
        let me = self.me_id;
        self.update_message(channel, mid, |m| crate::reactions::toggle(&mut m.reactions, &name, me, on));
        if let Some(r) = self.refreshes.get_mut(&channel) {
            r.reacted.insert(mid);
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
        self.return_to_latest(channel);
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
        if self.reply_blocked(channel) {
            return;
        }
        let reply = self.take_reply(channel);
        let out = Outgoing { local: self.next_local, content: String::new(), sticker: None, images: Vec::new(), gif: Some(url), state: OutState::Sending, reply, gone: false };
        self.next_local += 1;
        self.spawn_send(channel, &out);
        let log = self.logs.entry(channel).or_default();
        log.outbox.push(out);
        self.return_to_latest(channel);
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
        self.modal = modal;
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
                // Мерим содержимое отдельно от панели: её min_rect сохраняет прошлую высоту.
                let top = ui.cursor().top();
                ui.scope(|ui| self.ui_composer(ui, ch, composer_id, modal, people)).response.rect.bottom() - top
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

        let window = self.window.as_ref().filter(|w| w.channel == ch.id).map(|w| (w.req, w.loading_newer, w.newer_error.clone()));
        let away = self.is_away(ch.id);
        let log = self.feed(ch.id);
        let place = log.place;
        // строка, к которой привязана прокрутка: низ и высота (от начала содержимого)
        let mut placed: Option<(f32, f32)> = None;
        let older_error = log.error.clone().filter(|_| window.is_some());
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
        let view_top = ui.available_rect_before_wrap().top();
        let mut visible: Option<(i64, f32)> = None;
        let mut drawn: Vec<i64> = Vec::new();
        let out = egui::ScrollArea::vertical()
            .id_salt(("chat-feed", ch.id, window.as_ref().map(|w| w.0)))
            .stick_to_bottom(window.is_none() && !away && place.is_none())
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;
                let origin = ui.cursor().min.y;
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
                } else if let Some(e) = &older_error {
                    if page_error(ui, e) {
                        act = FeedAct::LoadPage(Side::Older);
                    }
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
                        && m.reply_to.is_none()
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
                        quote: m.reply_to.is_some(),
                        editing: self.editing.as_ref().is_some_and(|e| e.id == m.id),
                    };
                    let top = ui.cursor().min.y;
                    let mut seen = |h: f32| {
                        let bottom = top + h;
                        if visible.is_none() && bottom > view_top {
                            visible = Some((m.id, bottom - origin));
                        }
                        if place.is_some_and(|p| matches!(p, Place::Center(id) | Place::Keep { id, .. } if id == m.id)) {
                            placed = Some((bottom - origin, h));
                        }
                    };
                    // строка с полем правки рисуется всегда: иначе оно потеряет фокус
                    if let Some(rh) = heights.get(&m.id).filter(|rh| rh.key == key && !key.editing) {
                        let clip = ui.clip_rect();
                        if top + rh.h < clip.top() - CULL_MARGIN || top > clip.bottom() + CULL_MARGIN {
                            ui.add_space(rh.h);
                            seen(rh.h);
                            continue;
                        }
                    }
                    drawn.push(m.id);
                    if new_day {
                        day_separator(ui, m.created_at);
                    }
                    if let Some(a) = self.message_row(ui, m, grouped, people) {
                        act = a;
                    }
                    let h = ui.cursor().min.y - top;
                    heights.insert(m.id, RowHeight { key, h });
                    seen(h);
                }
                if let Some((_, loading, error)) = &window {
                    if let Some(e) = error {
                        if page_error(ui, e) {
                            act = FeedAct::LoadPage(Side::Newer);
                        }
                    } else {
                        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
                        if *loading {
                            egui::Spinner::new().size(20.0).color(t::p().accent).paint_at(ui, Rect::from_center_size(r.center(), vec2(20.0, 20.0)));
                        }
                    }
                }
                for o in &outbox {
                    if let Some(a) = outgoing_row(ui, o, &mut self.spoilers) {
                        act = a;
                    }
                }
                // под кнопкой «К последним сообщениям» не должно быть ничего нужного
                ui.add_space(if away { LATEST_ROOM } else { 8.0 });
            });
        #[cfg(test)]
        {
            self.feed_id = Some(out.id);
        }
        // меню рисует строка сообщения; без неё оно не закроется само, а Esc будет считаться его
        self.msg_menu.take_if(|(id, _)| !drawn.contains(id));
        self.react_menu.take_if(|id| !drawn.contains(id));
        self.react_picker.take_if(|(id, _)| !drawn.contains(id));
        let bottom = (out.content_size.y - out.inner_rect.height()).max(0.0);
        let mut offset = out.state.offset.y;
        let mut arrived = None;
        #[cfg(debug_assertions)]
        let scroll_top = std::mem::take(&mut self.scroll_top);
        let log = self.feed(ch.id);
        log.msgs = msgs;
        log.heights = heights;
        log.outbox = outbox;
        if let Some(p) = place {
            let want = placed.map(|(low, h)| match p {
                Place::Center(_) => low - h / 2.0 - out.inner_rect.height() / 2.0,
                Place::Keep { y, .. } => low - y,
            });
            match want.map(|w| w.clamp(0.0, bottom)) {
                Some(want) if (want - offset).abs() > 0.5 && log.place_tries < PLACE_TRIES => {
                    log.place_tries += 1;
                    offset = want;
                    let mut st = out.state;
                    st.offset.y = want;
                    st.store(ui.ctx(), out.id);
                    ui.ctx().request_discard("chat: place row");
                }
                // строка на месте (или её уже нет)
                found => {
                    log.place = None;
                    if let (Place::Center(id), Some(_)) = (p, found) {
                        arrived = Some(id);
                    }
                }
            }
        }
        log.at_bottom = offset >= bottom - BOTTOM_EPS;
        log.visible = visible.map(|(id, low)| (id, low - offset));
        let placing = log.place.is_some();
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
        if scroll_top {
            let mut st = out.state;
            st.offset.y = 0.0;
            st.store(ui.ctx(), out.id);
            ui.ctx().request_repaint();
        }
        if scroll_to_bottom && (out.state.offset.y - bottom).abs() > 0.5 {
            let mut st = out.state;
            st.offset.y = bottom;
            st.store(ui.ctx(), out.id);
            ui.ctx().request_discard("chat: scroll to bottom");
        }
        let near_top = out.state.offset.y < LOAD_OLDER_MARGIN;
        let shown = log.shown_frames > 3;
        let older_wanted = !log.reached_start && !log.loading_older && log.error.is_none() && !log.msgs.is_empty();
        // всё загруженное удалено, а история ещё есть
        let emptied = log.msgs.is_empty() && !log.reached_start && !log.loading && !log.loading_older && log.error.is_none() && !live_only;
        if let Some(w) = self.window.as_ref().filter(|w| w.channel == ch.id) {
            // короткое окно может целиком поместиться на экране — догружаем и тогда
            let older = shown && !placing && near_top && w.wants(Side::Older);
            let newer = shown && !placing && bottom - offset < LOAD_OLDER_MARGIN && w.wants(Side::Newer);
            if older {
                self.fetch_window(Side::Older);
            }
            if newer {
                self.fetch_window(Side::Newer);
            }
        } else if shown && near_top && older_wanted {
            // и когда лента короче экрана: после сверки в ней могло остаться мало сообщений
            self.fetch(ch.id, Mode::Older);
        } else if emptied {
            self.fetch(ch.id, Mode::Latest);
        }
        if let Some(id) = arrived {
            self.flash = Some((id, ui.input(|i| i.time)));
        }
        if window.is_none() && away && !placing && offset >= bottom - BOTTOM_EPS {
            self.away = None;
        }
        if self.is_away(ch.id) && to_latest_button(ui, out.inner_rect) {
            self.return_to_latest(ch.id);
        }
        match act {
            FeedAct::None => {}
            FeedAct::LoadPage(side) => self.fetch_window(side),
            FeedAct::Retry(local) => self.retry(ch.id, local),
            FeedAct::Discard(local) => self.logs.entry(ch.id).or_default().outbox.retain(|o| o.local != local),
            FeedAct::SendPlain(local) => self.send_without_reply(ch.id, local),
            FeedAct::Reply(mid) => {
                if let Some(m) = self.message(ch.id, mid).cloned() {
                    self.start_reply(ch.id, &m);
                    ui.memory_mut(|mem| mem.request_focus(Id::new(("composer", ch.id))));
                }
            }
            FeedAct::Edit(mid) => {
                if let Some(m) = self.message(ch.id, mid).cloned() {
                    self.start_edit(ch.id, &m);
                }
            }
            FeedAct::SaveEdit | FeedAct::CancelEdit => {
                if matches!(act, FeedAct::SaveEdit) {
                    self.save_edit();
                } else {
                    self.editing = None;
                }
                // закрыто или сохраняется — дальше можно писать; ошибка или вопрос — остаёмся в поле правки
                if self.editing.as_ref().is_none_or(|e| e.saving) {
                    ui.memory_mut(|mem| mem.request_focus(Id::new(("composer", ch.id))));
                }
            }
            FeedAct::Jump(id) => self.jump_to(ch.id, id),
            FeedAct::Open(id) => self.lightbox = Some(id),
            FeedAct::Copy(id) => self.copy_image(id),
            FeedAct::Save(att) => self.save_image(&att),
            FeedAct::Delete { mid, confirm } => {
                if confirm {
                    let preview = self.message(ch.id, mid).map(delete_preview).unwrap_or_default();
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
        let editing = self.editing.as_ref().is_some_and(|e| e.id == m.id);
        let author = people.resolve(crate::people::from_author(&m.author));
        let mut act = None;
        let gutter = 56.0;
        let top_pad = if grouped { 3.0 } else { 16.0 };
        ui.add_space(top_pad);
        let start = ui.cursor().min;
        let full_w = ui.available_width();
        // фон при наведении — рисуем под строкой после раскладки
        let bg_idx = ui.painter().add(egui::Shape::Noop);
        let flash_idx = ui.painter().add(egui::Shape::Noop);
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
                if let Some(orig) = m.reply_to
                    && self.quote_line(ui, m, people)
                {
                    act = Some(FeedAct::Jump(orig));
                }
                let sticker = m.sticker.as_deref().and_then(crate::reactions::sticker_cat);
                if editing {
                    if let Some(a) = self.edit_box(ui, m.id) {
                        act = Some(a);
                    }
                } else {
                    let text = if sticker.is_some() && crate::reactions::is_fallback(&m.content) { "" } else { &m.content };
                    if !text.is_empty() || m.edited_at.is_some() {
                        let click = crate::markup_ui::message(ui, m.id, text, t::font(15.0), t::p().text, &self.spoilers, &[], true, m.edited_at);
                        message_click(&mut self.spoilers, m.id, click);
                    }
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
        #[cfg(debug_assertions)]
        let hovered = hovered || self.hover_row == Some(m.id);
        if hovered {
            ui.painter().set(bg_idx, egui::Shape::rect_filled(row, CornerRadius::same(kit::R_ROW), t::p().row_hover));
        }
        if let Some((_, since)) = self.flash.filter(|(id, _)| *id == m.id) {
            let left = 1.0 - (ui.input(|i| i.time) - since) as f32 / FLASH_SECS;
            if left > 0.0 {
                let color = t::p().accent_soft.gamma_multiply(left);
                ui.painter().set(flash_idx, egui::Shape::rect_filled(row, CornerRadius::same(kit::R_ROW), color));
                ui.ctx().request_repaint();
            } else {
                self.flash = None;
            }
        }
        // ответить, изменить и удалить — при наведении (левее реакции) и по ПКМ на строке; во время правки кнопки
        // закрывали бы её поле
        let can_delete = !editing && (m.author.id == self.me_id || self.rights.manage);
        let can_edit = !editing && self.can_edit(m);
        let can_reply = !editing && self.rights.send && self.rights.history && !self.live_only.contains(&m.channel_id);
        let menu_here = self.msg_menu.is_some_and(|(id, _)| id == m.id);
        if can_reply && (hovered || menu_here) {
            let rr = Rect::from_center_size(pos2(row.right() - 56.0 - 34.0 * (can_delete as u8 + can_edit as u8) as f32, row.top() + 14.0), vec2(30.0, 24.0));
            let resp = ui.interact(rr, Id::new(("reply-btn", m.id)), Sense::click());
            ui.painter().rect_filled(rr, CornerRadius::same(8), if resp.hovered() { t::p().surface_2 } else { t::p().surface });
            ui.painter().rect_stroke(rr, CornerRadius::same(8), Stroke::new(1.0, t::p().border), StrokeKind::Inside);
            ui.painter().text(rr.center(), Align2::CENTER_CENTER, ph::ARROW_BEND_UP_LEFT, t::font(16.0), if resp.hovered() { t::p().text } else { t::p().text_muted });
            if resp.on_hover_text("Ответить").clicked() {
                act = Some(FeedAct::Reply(m.id));
            }
        }
        // своё сообщение можно и удалить: корзина правее
        if can_edit && (hovered || menu_here) {
            let er = Rect::from_center_size(pos2(row.right() - 90.0, row.top() + 14.0), vec2(30.0, 24.0));
            let resp = ui.interact(er, Id::new(("edit-btn", m.id)), Sense::click());
            ui.painter().rect_filled(er, CornerRadius::same(8), if resp.hovered() { t::p().surface_2 } else { t::p().surface });
            ui.painter().rect_stroke(er, CornerRadius::same(8), Stroke::new(1.0, t::p().border), StrokeKind::Inside);
            ui.painter().text(er.center(), Align2::CENTER_CENTER, ph::PENCIL_SIMPLE, t::font(16.0), if resp.hovered() { t::p().text } else { t::p().text_muted });
            if resp.on_hover_text("Редактировать").clicked() {
                act = Some(FeedAct::Edit(m.id));
            }
        }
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
        if (can_delete || can_reply) && hovered && !self.att_secondary && ui.input(|i| i.pointer.secondary_clicked())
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
                    if can_reply && kit::menu_item(ui, egui_phosphor::fill::ARROW_BEND_UP_LEFT, "Ответить", false).clicked() {
                        picked = Some(FeedAct::Reply(m.id));
                    }
                    if can_edit && kit::menu_item(ui, egui_phosphor::fill::PENCIL_SIMPLE, "Редактировать", false).clicked() {
                        picked = Some(FeedAct::Edit(m.id));
                    }
                    if can_delete && kit::menu_item(ui, egui_phosphor::fill::TRASH, "Удалить сообщение", true).clicked() {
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
        if self.rights.can_react(false) && !editing && (hovered || menu_open) {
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

    /// Поле правки вместо текста сообщения: Enter — сохранить, Shift+Enter — новая строка, Esc — отмена.
    fn edit_box(&mut self, ui: &mut Ui, mid: i64) -> Option<FeedAct> {
        let id = Id::new(("edit", mid));
        // Esc сначала закрывает открытое поверх (как при отмене ответа, см. ui_composer)
        let outside = self.overlay || egui::Popup::is_any_open(ui.ctx());
        let own_esc = outside || self.emoji_menu || self.gif_menu || self.msg_menu.is_some() || self.react_picker.is_some();
        let e = self.editing.as_mut()?;
        let mut act = None;
        let active = !self.modal && !e.saving && ui.memory(|m| m.has_focus(id));
        if active && !own_esc && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            if self.sticker_menu || self.react_menu.is_some() {
                self.sticker_menu = false;
                self.react_menu = None;
            } else {
                act = Some(FeedAct::CancelEdit);
            }
        }
        // Shift+Enter — новая строка
        if active && ui.input_mut(|i| take_plain_key(i, Key::Enter)) {
            act = Some(FeedAct::SaveEdit);
        }
        let text_c = if e.saving { t::p().text_muted } else { t::p().text };
        let mut layouter = |ui: &Ui, buf: &dyn egui::TextBuffer, wrap: f32| {
            ui.ctx().fonts_mut(|f| {
                let job = crate::markup_ui::edit_job(buf.as_str(), t::font(15.0), text_c, wrap, |s, font| {
                    f.layout_no_wrap(s.to_string(), font.clone(), text_c).size().x
                });
                f.layout_job(job)
            })
        };
        let border = if ui.memory(|m| m.has_focus(id)) { t::p().accent.gamma_multiply(0.7) } else { t::p().border };
        let frame = Frame::new().fill(t::p().surface_2).stroke(Stroke::new(1.0, border)).corner_radius(CornerRadius::same(kit::R_ROW)).inner_margin(Margin::symmetric(8, 4));
        let field = frame.show(ui, |ui| {
            let edit = TextEdit::multiline(&mut e.text)
                .layouter(&mut layouter)
                .id(id)
                .interactive(!e.saving)
                .frame(egui::Frame::NONE)
                .desired_rows(1)
                .desired_width(ui.available_width())
                .font(t::font(15.0))
                .margin(Margin::symmetric(4, 6))
                .return_key(KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter));
            let out = edit.show(ui);
            crate::emoji::paint::overlay(ui.painter(), &out.galley, out.galley_pos, crate::emoji::paint::EDIT_EMOJI_W - 2.0);
        });
        if let Some(error) = &e.error {
            ui.label(RichText::new(format!("{}  {error}", ph::WARNING_CIRCLE)).size(13.0).color(t::p().danger_text));
        }
        ui.scope(|ui| {
            ui.spacing_mut().interact_size.y = 18.0;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let hint = |ui: &mut Ui, s: &str| ui.label(RichText::new(s).size(12.5).color(t::p().text_muted));
                if e.saving {
                    hint(ui, "Сохраняем…");
                    return;
                }
                hint(ui, "Esc —");
                if link(ui, "отмена").clicked() {
                    act = Some(FeedAct::CancelEdit);
                }
                hint(ui, "· Enter —");
                if link(ui, "сохранить").clicked() {
                    act = Some(FeedAct::SaveEdit);
                }
                let n = e.text.chars().count();
                if n > limits::MESSAGE_MAX - 300 {
                    let color = if n > limits::MESSAGE_MAX { t::p().danger } else { t::p().text_muted };
                    ui.label(RichText::new(format!("· {n} / {}", limits::MESSAGE_MAX)).size(12.5).color(color));
                }
            });
        });
        if e.focus && !self.modal && act.is_none() {
            e.focus = false;
            ui.memory_mut(|m| m.request_focus(id));
            ui.scroll_to_rect(field.response.rect.expand(32.0), None);
        }
        // иначе egui по Esc снимет с поля фокус ещё до кода выше
        if !self.modal && !e.saving && act.is_none() {
            let filter = egui::EventFilter { horizontal_arrows: true, vertical_arrows: true, escape: true, ..Default::default() };
            ui.memory_mut(|m| m.set_focus_lock_filter(id, filter));
            if !own_esc && ui.memory(|m| m.has_focus(id)) {
                self.takes_esc = Some(ui.ctx().cumulative_frame_nr());
            }
        }
        act
    }

    /// Цитата над текстом ответа: полоса слева, имя и одна строка. Высота во всех состояниях одна — удаление исходного
    /// не сдвигает ленту. true — на доступную цитату нажали.
    fn quote_line(&self, ui: &mut Ui, m: &Message, people: &People) -> bool {
        let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), QUOTE_H), Sense::hover());
        let p = ui.painter();
        let (x, max, y) = (row.left() + 12.0, (row.width() - 12.0).max(8.0), row.center().y);
        let bar = |color| p.rect_filled(Rect::from_min_size(row.min, vec2(3.0, row.height())), CornerRadius::same(2), color);
        let Some(ReplyQuote::Message { author, kind, text, .. }) = &m.quote else {
            bar(t::p().border);
            let label = if m.quote.is_some() { "Сообщение удалено" } else { "Исходное сообщение недоступно" };
            let mut job = egui::text::LayoutJob::simple_singleline(label.into(), t::font(13.0), t::p().text_faint);
            job.sections[0].format.italics = true;
            job.wrap = egui::text::TextWrapping::truncate_at_width(max);
            let g = p.layout_job(job);
            p.galley(pos2(x, y - g.size().y / 2.0), g, t::p().text_faint);
            return false;
        };
        bar(t::p().accent);
        let id = Id::new(("quote", m.id));
        let hovered = ui.ctx().read_response(id).is_some_and(|r| r.hovered());
        let who = people.resolve(crate::people::from_author(author));
        let color = nick_color(self.name_colors.get(&author.id).copied(), self.in_server, || t::avatar_color(&author.name));
        let name_w = crate::banner::paint_truncated(p, pos2(x, y), Align2::LEFT_CENTER, who.shown_name(), t::semibold(13.0), color, max / 2.0);
        let label = match kind {
            QuoteKind::Text => text.clone(),
            QuoteKind::Attachment => format!("{}  Вложение", ph::PAPERCLIP),
            QuoteKind::Sticker => format!("{}  Стикер", ph::STICKER),
        };
        let used = name_w + 7.0;
        let text_color = if hovered { t::p().text } else { t::p().text_muted };
        let text_w = crate::markup_ui::line(p, pos2(x + used, y), &label, t::font(13.0), text_color, max - used);
        // нажимается только нарисованное, а не вся строка
        let hit = Rect::from_min_max(row.min, pos2((x + used + text_w).min(row.right()), row.bottom()));
        ui.interact(hit, id, Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
    }

    pub fn search_preview(&mut self, ui: &mut Ui, image: &Attachment) {
        let p = t::p();
        let size = vec2(120.0_f32.min(ui.available_width()), 60.0);
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        if !ui.is_rect_visible(rect) {
            return;
        }
        self.request_image(image.id);
        self.touch_image(image.id);
        let radius = CornerRadius::same(kit::R_ROW);
        ui.painter().rect_filled(rect, radius, p.surface_2);
        match self.images.get(&image.id) {
            Some(Img::Ready(tex)) => {
                let src = tex.size_vec2();
                let scale = (size.x / src.x).min(size.y / src.y).min(1.0);
                let fit = Rect::from_center_size(rect.center(), src * scale);
                egui::Image::new(tex).corner_radius(radius).paint_at(ui, fit);
            }
            Some(Img::Failed(_)) => {
                ui.painter().text(rect.center(), Align2::CENTER_CENTER, ph::IMAGE_BROKEN, t::font(16.0), p.text_muted);
            }
            _ => {
                egui::Spinner::new().size(16.0).color(p.text_muted)
                    .paint_at(ui, Rect::from_center_size(rect.center(), vec2(16.0, 16.0)));
            }
        }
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
    fn ui_composer(&mut self, ui: &mut Ui, ch: &Channel, id: Id, modal: bool, people: &People) {
        self.takes_esc = None;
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
        let mut edit_last = false;
        let mut bar = None;
        let d = self.drafts.entry(ch.id).or_default();
        let blocked = reply_block(d, &self.rights);
        if blocked.is_some() {
            self.sticker_menu = false;
            self.gif_menu = false;
        }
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
                if let Some(r) = &d.reply {
                    let who = people.resolve(crate::people::from_author(&r.author));
                    let ping = (self.in_server && r.author.id != self.me_id).then_some(r.ping);
                    bar = reply_bar(ui, ch.id, who.shown_name(), ping, blocked);
                    ui.add_space(4.0);
                }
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
                    let st = ui.add_enabled_ui(blocked.is_none(), |ui| kit::icon_button(ui, ph::STICKER, if sticker_open { kit::IconState::Active } else { kit::IconState::Normal }, "Стикеры")).inner;
                    if st.clicked() {
                        toggle_stickers = true;
                    }
                    sticker_anchor = Some(st.rect);
                    let em = kit::icon_button(ui, ph::SMILEY, if self.emoji_menu { kit::IconState::Active } else { kit::IconState::Normal }, "Эмодзи");
                    if em.clicked() {
                        toggle_emoji = true;
                    }
                    emoji_anchor = Some(em.rect);
                    let gf = ui.add_enabled_ui(blocked.is_none(), |ui| kit::icon_button(ui, ph::GIF, if self.gif_menu { kit::IconState::Active } else { kit::IconState::Normal }, "GIF")).inner;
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
                    // Esc отменяет ответ последним: сначала закрывается открытое. Панели эмодзи и GIF и меню сообщения ловят
                    // Esc сами, стикеры и выбор реакции — нет.
                    // Меню и карточки вне чата — тоже: и те, что ещё открыты, и те, что уже закрылись этим нажатием.
                    let outside = self.overlay || egui::Popup::is_any_open(ui.ctx());
                    let own_esc = outside || self.emoji_menu || self.gif_menu || self.msg_menu.is_some() || self.react_picker.is_some();
                    if d.reply.is_some()
                        && !modal
                        && !own_esc
                        && ui.memory(|m| m.has_focus(id))
                        && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
                    {
                        if self.sticker_menu || self.react_menu.is_some() {
                            self.sticker_menu = false;
                            self.react_menu = None;
                        } else {
                            d.reply = None;
                        }
                    }
                    // ↑ в пустом поле — изменить своё последнее сообщение
                    if d.text.is_empty()
                        && d.images.is_empty()
                        && d.reply.is_none()
                        && !modal
                        && !own_esc
                        && !self.sticker_menu
                        && self.react_menu.is_none()
                        && ui.memory(|m| m.has_focus(id))
                        && ui.input_mut(|i| take_plain_key(i, Key::ArrowUp))
                    {
                        edit_last = true;
                    }
                    let can_send = blocked.is_none() && (!d.text.trim().is_empty() || !d.images.is_empty());
                    let w = ui.available_width() - 40.0;
                    // Enter — отправить, Shift+Enter — новая строка
                    let enter = !modal
                        && ui.memory(|m| m.has_focus(id))
                        && ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift && !i.modifiers.ctrl && !i.modifiers.alt);
                    let text_c = t::p().text;
                    let mut layouter = |ui: &Ui, buf: &dyn egui::TextBuffer, wrap: f32| {
                        ui.ctx().fonts_mut(|f| {
                            let job = crate::markup_ui::edit_job(buf.as_str(), t::font(15.0), text_c, wrap, |s, font| {
                                f.layout_no_wrap(s.to_string(), font.clone(), text_c).size().x
                            });
                            f.layout_job(job)
                        })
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
                    // Вертикальная раскладка позволяет области сжаться по высоте текста.
                    ui.vertical(|ui| {
                        let max_height = 200.0;
                        // При замере панели область прокрутки может вырасти до лимита.
                        egui::ScrollArea::vertical()
                            .id_salt(("composer-scroll", ch.id))
                            .max_height(max_height)
                            .min_scrolled_height(max_height)
                            .max_width(w)
                            .show(ui, |ui| {
                                // Минимальная высота строки ввода совпадает с высотой кнопок.
                                ui.horizontal(|ui| {
                                    let out = edit.show(ui);
                                    crate::emoji::paint::overlay(ui.painter(), &out.galley, out.galley_pos, crate::emoji::paint::EDIT_EMOJI_W - 2.0);
                                });
                            });
                    });
                    // иначе egui по Esc снимет с поля фокус ещё до кода выше (остальное — как ставит само поле)
                    if d.reply.is_some() && !modal {
                        let filter = egui::EventFilter { horizontal_arrows: true, vertical_arrows: true, escape: true, ..Default::default() };
                        ui.memory_mut(|m| m.set_focus_lock_filter(id, filter));
                        if !own_esc && ui.memory(|m| m.has_focus(id)) {
                            self.takes_esc = Some(ui.ctx().cumulative_frame_nr());
                        }
                    }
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
        match bar {
            Some(BarAct::Ping) => {
                if let Some(r) = &mut d.reply {
                    r.ping = !r.ping;
                }
            }
            Some(BarAct::Cancel) => {
                self.cancel_reply(ch.id);
                ui.memory_mut(|m| m.request_focus(id));
            }
            None => {}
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
        if edit_last {
            let last = self.feed(ch.id).msgs.clone().into_iter().rev().find(|m| self.can_edit(m));
            if let Some(m) = last {
                self.start_edit(ch.id, &m);
            }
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
    /// Ответить на сообщение.
    Reply(i64),
    /// Открыть правку сообщения, сохранить её, отменить.
    Edit(i64),
    SaveEdit,
    CancelEdit,
    /// Перейти к исходному сообщению.
    Jump(i64),
    /// «Повторить» загрузку страницы окна.
    LoadPage(Side),
    /// Отправить неотправленный ответ обычным сообщением.
    SendPlain(u64),
    React { mid: i64, name: String, on: bool },
    /// Удалить сообщение: `confirm` — сначала спросить (Shift+клик — сразу).
    Delete { mid: i64, confirm: bool },
}

pub(crate) fn edited_tooltip(at: i64) -> String {
    format!("Изменено {}", local(at).format("%d.%m.%Y %H:%M"))
}

pub(crate) fn message_click(spoilers: &mut crate::markup_ui::Spoilers, id: i64, click: Option<crate::markup_ui::Click>) {
    match click {
        Some(crate::markup_ui::Click::Spoiler(i)) => spoilers.toggle(id, i),
        Some(crate::markup_ui::Click::Link(url)) => crate::desktop::open_url(&url),
        None => {}
    }
}

/// Высота строки цитаты.
const QUOTE_H: f32 = 20.0;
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
        ellipsize(&crate::markup::plain(&m.content), 160)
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

/// Страница окна не загрузилась; true — «Повторить».
fn page_error(ui: &mut Ui, error: &str) -> bool {
    let mut retry = false;
    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        ui.add_space(56.0);
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.label(RichText::new(format!("{}  {error}", ph::WARNING_CIRCLE)).size(12.5).color(t::p().danger_text));
        retry = link(ui, "Повторить").clicked();
    });
    #[cfg(test)]
    ui.data_mut(|d| d.insert_temp(Id::new("page-error"), ui.min_rect().bottom()));
    ui.add_space(8.0);
    retry
}

/// Кнопка внизу ленты, пока открыто старое место.
fn to_latest_button(ui: &Ui, feed: Rect) -> bool {
    egui::Area::new(Id::new("chat-to-latest"))
        .order(egui::Order::Middle)
        .pivot(Align2::CENTER_BOTTOM)
        .fixed_pos(feed.center_bottom() - vec2(0.0, 12.0))
        .show(ui.ctx(), |ui| kit::button(ui, kit::ButtonKind::Secondary, "К последним сообщениям", Some(egui_phosphor::fill::ARROW_DOWN)).clicked())
        .inner
}

fn outgoing_row(ui: &mut Ui, o: &Outgoing, spoilers: &mut crate::markup_ui::Spoilers) -> Option<FeedAct> {
    let mut act = None;
    ui.add_space(4.0);
    ui.horizontal_top(|ui| {
        ui.add_space(56.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            if let Some(r) = &o.reply {
                let text = format!("{}  Ответ: {}", ph::ARROW_BEND_UP_LEFT, r.name);
                ui.add(egui::Label::new(RichText::new(text).size(12.5).color(t::p().text_muted)).truncate());
            }
            if !o.content.is_empty() {
                // Локальные id начинаются с 1, серверные id положительны.
                let id = (o.local as i64).wrapping_neg();
                let click = crate::markup_ui::message(ui, id, &o.content, t::font(15.0), t::p().text_muted, spoilers, &[], false, None);
                message_click(spoilers, id, click);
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
                        if o.gone {
                            if link(ui, "Отправить без ответа").clicked() {
                                act = Some(FeedAct::SendPlain(o.local));
                            }
                        } else if link(ui, "Повторить").clicked() {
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

/// Нажатие в строке «Ответ: Имя» над полем ввода.
enum BarAct {
    Ping,
    Cancel,
}

/// Строка «Ответ: Имя» над полем ввода: «@ вкл/выкл» (`ping`; None — переключателя нет) и крестик. `blocked` — почему
/// ответить нельзя (вместо имени и переключателя). Имя обрезается, кнопки всегда видны.
fn reply_bar(ui: &mut Ui, channel: i64, name: &str, ping: Option<bool>, blocked: Option<&str>) -> Option<BarAct> {
    let mut act = None;
    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
    ui.interact(row, Id::new(("reply-bar", channel)), Sense::hover());
    let y = row.center().y - 1.0;
    let close = Rect::from_center_size(pos2(row.right() - 14.0, y), vec2(24.0, 24.0));
    let resp = ui.interact(close, Id::new(("reply-close", channel)), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(close, CornerRadius::same(8), t::p().row_hover);
    }
    ui.painter().text(close.center(), Align2::CENTER_CENTER, ph::X, t::font(14.0), if resp.hovered() { t::p().text } else { t::p().text_muted });
    if resp.on_hover_text("Не отвечать (Esc)").clicked() {
        act = Some(BarAct::Cancel);
    }
    let mut right = close.left() - 6.0;
    if let (Some(on), None) = (ping, blocked) {
        let (bg, fg) = if on { (t::p().accent_soft, t::p().accent_text) } else { (t::p().surface, t::p().text_faint) };
        let g = ui.painter().layout_no_wrap(if on { "@ вкл" } else { "@ выкл" }.into(), t::semibold(12.5), fg);
        let pill = Rect::from_min_max(pos2(right - g.size().x - 18.0, y - 11.0), pos2(right, y + 11.0));
        let resp = ui.interact(pill, Id::new(("reply-ping", channel)), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
        ui.painter().rect_filled(pill, CornerRadius::same(8), bg);
        ui.painter().galley(pill.center() - g.size() / 2.0, g, fg);
        if resp.on_hover_text(if on { "Автор получит уведомление" } else { "Автор не получит уведомление" }).clicked() {
            act = Some(BarAct::Ping);
        }
        right = pill.left() - 8.0;
    }
    let p = ui.painter();
    let icon = if blocked.is_some() { t::p().danger_text } else { t::p().accent };
    p.text(pos2(row.left() + 14.0, y), Align2::CENTER_CENTER, ph::ARROW_BEND_UP_LEFT, t::font(15.0), icon);
    let x = row.left() + 30.0;
    match blocked {
        Some(why) => {
            crate::banner::paint_truncated(p, pos2(x, y), Align2::LEFT_CENTER, why, t::font(13.0), t::p().danger_text, right - x);
        }
        None => {
            let w = crate::banner::paint_truncated(p, pos2(x, y), Align2::LEFT_CENTER, "Ответ: ", t::font(13.0), t::p().text_muted, right - x);
            crate::banner::paint_truncated(p, pos2(x + w, y), Align2::LEFT_CENTER, name, t::semibold(13.0), t::p().text, right - x - w);
        }
    }
    p.hline(row.x_range(), row.bottom() - 1.0, Stroke::new(1.0, t::p().border));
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

async fn run_stream(api: Api, tx: EventSender, ctx: egui::Context) {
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

/// Вставить/обновить сообщения, сохраняя порядок по id. Более новый текст старым не заменяется.
fn merge(list: &mut Vec<Message>, new: Vec<Message>) {
    for mut m in new {
        match list.binary_search_by_key(&m.id, |x| x.id) {
            Ok(i) => {
                if list[i].edited_at > m.edited_at {
                    m.content = std::mem::take(&mut list[i].content);
                    m.edited_at = list[i].edited_at;
                }
                // цитата — так же; «недоступно» (её нет) не заменяется
                let newer = match (&list[i].quote, &m.quote) {
                    (Some(ReplyQuote::Deleted), Some(ReplyQuote::Message { .. })) => true,
                    (Some(ReplyQuote::Message { edited_at: old, .. }), Some(ReplyQuote::Message { edited_at: new, .. })) => old > new,
                    _ => false,
                };
                if newer {
                    m.quote = list[i].quote.take();
                }
                list[i] = m;
            }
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
pub fn time_label(ts: i64, with_day: bool) -> String {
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
pub fn nick_color(role: Option<Color32>, in_server: bool, avatar: impl FnOnce() -> Color32) -> Color32 {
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
            quote: None,
            reply_ping: false,
            attachments: vec![],
            reactions: Vec::new(),
            sticker: None,
            mention_everyone: None,
        }
    }

    #[test]
    fn delete_preview_strips_markup_and_hides_spoilers_before_truncation() {
        let mut m = msg(1);
        m.content = format!("**Да** ||{}|| *после*\n`код`", "секрет ".repeat(40));
        assert_eq!(delete_preview(&m), "Да [спойлер] после\nкод");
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

    #[test]
    fn event_budget_counts_internal_replies_and_preserves_call_order() {
        let (_rt, mut c) = chat();
        let call = proto::CallInfo { channel_id: 7, caller_id: 3, started_at: 100, ringing: true, participants: vec![3] };
        c.tx.send(Ev::Server(ServerEvent::Call { channel_id: 7, call: Some(call) })).unwrap();
        c.tx.send(Ev::Notice("a".into())).unwrap();
        c.tx.send(Ev::Notice("b".into())).unwrap();
        c.tx.send(Ev::Server(ServerEvent::Call { channel_id: 7, call: None })).unwrap();
        c.tx.send(Ev::Server(ServerEvent::Hello)).unwrap();
        assert_eq!(c.pending_events(), 5);
        let mut budget = 2;
        assert!(matches!(c.next_event_logic(&mut budget), Some(ServerEvent::Call { call: Some(_), .. })));
        assert!(c.next_event_logic(&mut budget).is_none());
        assert_eq!(budget, 0);
        assert_eq!(c.pending_events(), 3);
        assert_eq!(c.notice.as_ref().unwrap().0, "a");
        budget = 2;
        assert!(matches!(c.next_event_logic(&mut budget), Some(ServerEvent::Call { call: None, .. })));
        assert_eq!(c.notice.as_ref().unwrap().0, "b");
        assert!(c.next_event_logic(&mut budget).is_none());
        assert!(matches!(c.next_event(), Some(ServerEvent::Hello)));
        assert_eq!(c.pending_events(), 0);
    }

    #[test]
    fn logic_defers_image_once_without_blocking_live_messages() {
        let (_rt, mut c) = chat();
        c.images.insert(50, Img::Loading(1));
        c.tx.send(Ev::Image { id: 50, req: 1, res: Ok((image(), None)) }).unwrap();
        c.tx.send(Ev::Server(ServerEvent::MessageCreated { message: msg(42) })).unwrap();
        let mut budget = 2;
        assert!(matches!(c.next_event_logic(&mut budget), Some(ServerEvent::MessageCreated { message }) if message.id == 42));
        assert_eq!(budget, 0);
        budget = 1;
        assert!(c.next_event_logic(&mut budget).is_none());
        assert_eq!(budget, 1, "отложенное не обрабатываем снова в фоне");
        assert_eq!(c.pending_events(), 1);
        assert!(matches!(c.images.get(&50), Some(Img::Loading(1))));
        assert!(c.next_event_budgeted(&mut budget).is_none());
        assert_eq!(budget, 0);
        assert!(matches!(c.images.get(&50), Some(Img::Ready(_))));
        assert_eq!(c.pending_events(), 0);
        assert!(c.next_event().is_none());
    }

    #[test]
    fn deferred_images_recheck_request_and_reset_isolates_inflight_senders() {
        let (_rt, mut c) = chat();
        let old = c.tx.clone();
        c.images.insert(50, Img::Loading(1));
        old.send(Ev::Image { id: 50, req: 1, res: Ok((image(), None)) }).unwrap();
        let mut budget = 2;
        assert!(c.next_event_logic(&mut budget).is_none());
        c.images.insert(50, Img::Loading(2));
        assert!(c.next_event().is_none());
        assert!(matches!(c.images.get(&50), Some(Img::Loading(2))));
        old.send(Ev::Image { id: 50, req: 2, res: Ok((image(), None)) }).unwrap();
        assert!(c.next_event_logic(&mut budget).is_none());
        assert_eq!(c.pending_events(), 1);
        c.reset();
        assert!(old.send(Ev::Server(ServerEvent::Hello)).is_err());
        assert_eq!(c.pending_events(), 0);
        assert!(c.next_event().is_none());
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
        size: egui::Vec2,
        /// Открытое меню egui вне чата: рисуется до чата (true) или после (false).
        popup: Option<bool>,
        mods: Modifiers,
        /// Модификаторы отпустили в том же кадре, сразу после клавиши.
        released: bool,
    }

    impl OnScreen {
        fn new(text: &str, window: bool) -> Self {
            let (rt, mut chat) = chat();
            t::install_for_test(&chat.ctx);
            let people = People::new(rt.handle().clone(), chat.ctx.clone(), Api::new("http://127.0.0.1:9", None));
            chat.open(1);
            history(&mut chat, 0, vec![]);
            chat.drafts.entry(1).or_default().text = text.into();
            Self { _rt: rt, chat, people, window, size: vec2(880.0, 560.0), popup: None, mods: Modifiers::NONE, released: false }
        }

        /// Кадр; возвращает, досталось ли нажатие `key` окну (оно рисуется после чата).
        fn frame(&mut self, key: Option<Key>) -> bool {
            self.draw(key).0
        }

        fn draw(&mut self, key: Option<Key>) -> (bool, egui::FullOutput) {
            let mods = self.mods;
            let press = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: mods };
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), self.size)),
                events: std::iter::once(egui::Event::ModifiersChanged(mods)).chain(key.into_iter().map(press)).chain(self.released.then_some(egui::Event::ModifiersChanged(Modifiers::NONE))).collect(),
                ..Default::default()
            };
            let ch: Channel = serde_json::from_value(serde_json::json!({ "id": 1, "name": "общий", "kind": "text", "server_id": 1 })).unwrap();
            let mut left = false;
            let (chat, people, window, popup) = (&mut self.chat, &self.people, self.window, self.popup);
            let ctx = chat.ctx.clone();
            let menu = |ui: &Ui, now: bool| {
                if popup == Some(now) {
                    egui::Popup::new(Id::new("test-popup"), ui.ctx().clone(), pos2(20.0, 20.0), ui.layer_id()).open_memory(None).show(|ui| ui.label("меню"));
                }
            };
            let mut out = ctx.run_ui(input, |ui| {
                chat.set_overlay(egui::Popup::is_any_open(ui.ctx()));
                menu(ui, true);
                chat.ui(ui, &ch, window, people);
                menu(ui, false);
                left |= key.is_some_and(|k| ui.input(|i| i.key_pressed(k)));
                if window {
                    kit::modal(ui.ctx(), "test-window", "Окно", 300.0, |ui| {
                        ui.label("текст");
                    });
                }
            });
            out.textures_delta.clear(); // рисовать нечем
            (left, out)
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
    fn composer_grows_scrolls_and_shrinks() {
        let short = "черновик";
        let mut s = OnScreen::new(short, false);
        s.size = vec2(660.0, 560.0);
        s.frames();
        assert_eq!(s.chat.composer_h, 72.0);

        let painted_draft = |s: &mut OnScreen| {
            let (_, out) = s.draw(None);
            out.shapes.into_iter().find_map(|shape| match shape.shape {
                egui::Shape::Text(text) if text.galley.text() == s.draft() => Some((text, shape.clip_rect)),
                _ => None,
            }).unwrap_or_else(|| panic!("черновик длиной {} не нарисован, высота панели {}", s.draft().len(), s.chat.composer_h))
        };
        let draft = "A long draft to compare the soft wrap and bottom panel. ".repeat(2);
        s.chat.drafts.get_mut(&1).unwrap().text = draft;
        for _ in 0..3 {
            s.frame(None);
        }
        let (text, clip) = painted_draft(&mut s);
        assert_eq!(text.galley.rows.len(), 2);
        let bottom = text.pos.y + text.galley.rows.last().unwrap().rect().bottom();
        assert!(bottom <= clip.bottom(), "низ второй строки {bottom}, граница {}", clip.bottom());
        assert!(s.chat.composer_h > 72.0);

        s.chat.drafts.get_mut(&1).unwrap().text = "Длинный черновик\n".repeat(19) + "Последняя строка";
        let id = Id::new(("composer", 1i64));
        s.chat.ctx.memory_mut(|m| m.request_focus(id));
        let mut state = egui::text_edit::TextEditState::load(&s.chat.ctx, id).unwrap();
        state.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(0))));
        state.store(&s.chat.ctx, id);
        s.mods = Modifiers::CTRL | Modifiers::COMMAND;
        s.frame(Some(Key::End));
        s.mods = Modifiers::NONE;
        // Даём штатной анимации прокрутки закончиться.
        for _ in 0..24 {
            s.frame(None);
        }
        let (text, clip) = painted_draft(&mut s);
        assert_eq!(text.galley.rows.len(), 20);
        assert_eq!(clip.height(), 200.0);
        assert!(text.pos.y < clip.top(), "верх черновика прокручен");
        let state = egui::text_edit::TextEditState::load(&s.chat.ctx, id).unwrap();
        let cursor = state.cursor.char_range().unwrap().primary;
        assert_eq!(cursor.index, text.galley.end().index);
        let cursor_rect = text.galley.pos_from_cursor(cursor).translate(text.pos.to_vec2());
        assert!(clip.contains_rect(cursor_rect), "курсор {cursor_rect:?} вне области {clip:?}");

        s.chat.drafts.get_mut(&1).unwrap().text = short.into();
        s.frames();
        assert_eq!(s.chat.composer_h, 72.0);
        painted_draft(&mut s);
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

    /// ЛС: отправленное до загрузки истории старше полной страницы. Между ними может быть пропуск, поэтому остаётся
    /// страница, а отправленное загрузится при прокрутке вверх.
    #[test]
    fn dm_sent_message_leaves_no_gap() {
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
        assert_eq!(ids(&c), (100..100 + page).collect::<Vec<_>>());
        assert!(!c.logs[&1].reached_start);
    }

    // ------------------------------------------------------------ ответы

    /// Ответ `id` на сообщение `to` с цитатой.
    fn reply(id: i64, to: i64) -> Message {
        let quote = ReplyQuote::Message { author: msg(to).author, kind: QuoteKind::Text, text: format!("m{to}"), edited_at: None };
        Message { reply_to: Some(to), quote: Some(quote), ..msg(id) }
    }

    /// Чат сервера, я — человек 9 (автор `msg` — человек 1).
    fn server_chat() -> (tokio::runtime::Runtime, Chat) {
        let (rt, mut c) = chat();
        c.in_server = true;
        c.me_id = 9;
        (rt, c)
    }

    fn target(c: &Chat, channel: i64) -> Option<(i64, bool, bool)> {
        c.drafts.get(&channel)?.reply.as_ref().map(|r| (r.id, r.ping, r.deleted))
    }

    /// Цели всех отправляемых сообщений канала 1: (id, «@»).
    fn out_replies(c: &Chat) -> Vec<Option<(i64, bool)>> {
        c.logs.get(&1).map(|l| l.outbox.iter().map(|o| o.reply.as_ref().map(|r| (r.id, r.ping))).collect()).unwrap_or_default()
    }

    fn api_error(code: &str) -> ApiError {
        ApiError { code: code.into(), message: "ошибка".into(), detail: String::new() }
    }

    #[test]
    fn reply_target_per_channel() {
        let (_rt, mut c) = server_chat();
        c.start_reply(1, &msg(5));
        c.start_reply(2, &msg(6));
        assert_eq!((target(&c, 1), target(&c, 2)), (Some((5, true, false)), Some((6, true, false))));
        // новая цель заменяет прежнюю и снова включает «@»
        c.drafts.get_mut(&1).unwrap().reply.as_mut().unwrap().ping = false;
        c.start_reply(1, &msg(7));
        assert_eq!(target(&c, 1), Some((7, true, false)));
        let image = PendingImage { local: 1, bytes: Arc::new(vec![1]), size: [0, 0], thumb: None, name: "f".into() };
        c.drafts.get_mut(&1).unwrap().images.push(image);
        c.drafts.get_mut(&1).unwrap().text = "текст".into();
        c.cancel_reply(1);
        assert_eq!((target(&c, 1), c.drafts[&1].text.as_str(), c.drafts[&1].images.len()), (None, "текст", 1));
        assert_eq!(target(&c, 2), Some((6, true, false)), "другой канал не затронут");
        c.clear_history(2);
        assert!(target(&c, 2).is_some(), "доступ к истории черновик не стирает");
        c.forget_channel(2);
        assert!(target(&c, 2).is_none());
    }

    #[test]
    fn every_send_takes_reply() {
        let (_rt, mut c) = server_chat();
        let sends: [fn(&mut Chat); 4] = [
            |c| {
                c.drafts.entry(1).or_default().text = "x".into();
                c.send(1);
            },
            |c| {
                let image = PendingImage { local: 99, bytes: Arc::new(vec![1]), size: [0, 0], thumb: None, name: "f".into() };
                c.drafts.entry(1).or_default().images.push(image);
                c.send(1);
            },
            |c| c.send_sticker(1, "cat-hello"),
            |c| c.send_gif(1, "http://gif".into()),
        ];
        for send in sends {
            c.start_reply(1, &msg(5));
            send(&mut c);
            assert_eq!(out_replies(&c).last(), Some(&Some((5, true))));
            assert!(target(&c, 1).is_none(), "цель ушла вместе с сообщением");
        }
        // вторая гифка подряд — уже не ответ
        c.send_gif(1, "http://gif".into());
        assert_eq!(out_replies(&c).last(), Some(&None));
        // повтор — с той же целью
        let local = c.logs[&1].outbox[0].local;
        c.tx.send(Ev::Sent { channel: 1, generation: 0, local, res: Err(api_error("network")) }).unwrap();
        assert!(c.next_event().is_none());
        c.retry(1, local);
        assert_eq!(out_replies(&c)[0], Some((5, true)));
    }

    #[test]
    fn no_ping_in_dm_or_to_self() {
        let (_rt, mut c) = server_chat();
        c.me_id = 1;
        c.start_reply(1, &msg(5));
        assert_eq!(target(&c, 1), Some((5, false, false)), "себе");
        c.me_id = 9;
        c.in_server = false;
        c.start_reply(1, &msg(5));
        assert_eq!(target(&c, 1), Some((5, false, false)), "ЛС");
    }

    #[test]
    fn deleted_or_closed_target_blocks_send() {
        let (_rt, mut c) = server_chat();
        let try_all = |c: &mut Chat| {
            c.send(1);
            c.send_sticker(1, "cat-hello");
            c.send_gif(1, "http://gif".into());
            (out_replies(c).len(), c.drafts[&1].text.clone(), target(c, 1).is_some())
        };
        c.start_reply(1, &msg(5));
        c.drafts.get_mut(&1).unwrap().text = "текст".into();
        c.rights.history = false;
        assert_eq!(reply_block(&c.drafts[&1], &c.rights), Some("Нет доступа к истории — ответить нельзя"));
        assert_eq!(try_all(&mut c), (0, "текст".into(), true));
        c.rights.history = true;
        assert_eq!(reply_block(&c.drafts[&1], &c.rights), None, "доступ вернулся");

        c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 4 });
        assert_eq!(target(&c, 1), Some((5, true, false)), "удалили другое");
        c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 5 });
        assert_eq!(reply_block(&c.drafts[&1], &c.rights), Some("Сообщение удалено — ответить нельзя"));
        assert_eq!(try_all(&mut c), (0, "текст".into(), true));
        c.cancel_reply(1);
        c.send(1);
        assert_eq!(out_replies(&c), [None]);
    }

    #[test]
    fn reply_gone_offers_plain_send() {
        let (_rt, mut c) = server_chat();
        c.start_reply(1, &msg(5));
        c.drafts.get_mut(&1).unwrap().text = "текст".into();
        c.send(1);
        let local = c.logs[&1].outbox[0].local;
        c.tx.send(Ev::Sent { channel: 1, generation: 0, local, res: Err(api_error("reply_gone")) }).unwrap();
        assert!(c.next_event().is_none());
        let o = &c.logs[&1].outbox[0];
        assert!(o.gone && matches!(&o.state, OutState::Failed(e) if e == "Исходное сообщение удалено"));
        c.send_without_reply(1, local);
        let o = &c.logs[&1].outbox[0];
        assert!(!o.gone && o.reply.is_none() && o.content == "текст" && matches!(o.state, OutState::Sending));
    }

    #[test]
    fn old_server_notice() {
        for (with_target, answer, notice) in [(true, msg(6), true), (true, reply(6, 5), false), (false, msg(6), false)] {
            let (_rt, mut c) = server_chat();
            if with_target {
                c.start_reply(1, &msg(5));
            }
            c.drafts.entry(1).or_default().text = "x".into();
            c.send(1);
            let local = c.logs[&1].outbox[0].local;
            c.tx.send(Ev::Sent { channel: 1, generation: 0, local, res: Ok(answer) }).unwrap();
            assert!(c.next_event().is_none());
            let text = c.notice.as_ref().map(|n| n.0.as_str());
            assert_eq!(text, notice.then_some("Сервер не поддерживает ответы, сообщение отправлено без цитаты"));
        }
    }

    fn quotes(c: &Chat) -> Vec<(i64, Option<bool>)> {
        c.logs[&1].msgs.iter().map(|m| (m.id, m.quote.as_ref().map(|q| *q == ReplyQuote::Deleted))).collect()
    }

    #[test]
    fn deleted_never_comes_back() {
        let (_rt, mut c) = server_chat();
        let closed = Message { quote: None, ..reply(8, 5) };
        c.on_server(&ServerEvent::MessageCreated { message: reply(6, 5) });
        c.open(1);
        history(&mut c, 0, vec![msg(5), reply(7, 5), closed]);
        c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 5 });
        assert_eq!(quotes(&c), [(7, Some(true)), (8, None)], "«недоступно» не меняется");
        assert_eq!(c.early.as_ref().unwrap()[&1][0].quote, Some(ReplyQuote::Deleted));
        // запоздавшие ответы и событие
        history(&mut c, 0, vec![msg(5), reply(9, 5)]);
        c.on_server(&ServerEvent::MessageCreated { message: reply(10, 5) });
        c.tx.send(Ev::Sent { channel: 1, generation: 0, local: 1, res: Ok(reply(11, 5)) }).unwrap();
        c.tx.send(Ev::Sent { channel: 1, generation: 0, local: 2, res: Ok(msg(5)) }).unwrap();
        assert!(c.next_event().is_none());
        assert_eq!(quotes(&c), [(7, Some(true)), (8, None), (9, Some(true)), (10, Some(true)), (11, Some(true))]);

        // лента ещё не загружена — id всё равно запомнен
        let (_rt, mut c) = server_chat();
        c.open(1);
        c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 5 });
        assert!(!c.logs[&1].loaded);
        history(&mut c, 0, vec![msg(5), reply(7, 5)]);
        assert_eq!(quotes(&c), [(7, Some(true))]);

        // сброс истории и пропажа канала id забывают: прежние ответы отсекает поколение
        for drop in [Chat::clear_history, Chat::forget_channel] {
            let (_rt, mut c) = server_chat();
            c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 5 });
            assert!(c.known.contains_key(&1));
            drop(&mut c, 1);
            assert!(!c.known.contains_key(&1));
            history(&mut c, 0, vec![msg(5)]);
            assert!(ids(&c).is_empty());
        }
    }

    fn edit_event(id: i64, text: &str, at: i64) -> ServerEvent {
        ServerEvent::MessageEdited { channel_id: 1, message_id: id, content: text.into(), edited_at: at }
    }

    fn version(id: i64, text: &str, at: i64) -> Message {
        Message { content: text.into(), edited_at: Some(at), ..msg(id) }
    }

    /// Тексты ленты канала 1 (у ответов — текст цитаты).
    fn texts(c: &Chat) -> Vec<String> {
        let text = |m: &Message| match &m.quote {
            Some(ReplyQuote::Message { text, kind, .. }) => format!("> {kind:?} {text}"),
            _ => m.content.clone(),
        };
        c.logs[&1].msgs.iter().map(text).collect()
    }

    #[test]
    fn edit_changes_message_and_quotes() {
        let (_rt, mut c) = server_chat();
        c.on_server(&ServerEvent::MessageCreated { message: msg(5) });
        c.open(1);
        let closed = Message { quote: None, content: "без цитаты".into(), ..reply(8, 5) };
        history(&mut c, 0, vec![msg(5), reply(7, 5), closed, reply(9, 4)]);
        c.on_server(&edit_event(5, "новый\n текст", 10));
        assert_eq!(texts(&c), ["новый\n текст", "> Text новый текст", "без цитаты", "> Text m4"]);
        assert_eq!(c.logs[&1].msgs[0].edited_at, Some(10));
        assert_eq!(c.early.as_ref().unwrap()[&1][0].content, "новый\n текст", "и в отложенных");
        c.on_server(&edit_event(5, "", 11));
        assert_eq!(texts(&c)[1], "> Attachment ", "остались только вложения");
    }

    #[test]
    fn old_text_never_comes_back() {
        let (_rt, mut c) = server_chat();
        c.open(1);
        // событие раньше истории, запрошенной до правки
        c.on_server(&edit_event(5, "второй", 20));
        history(&mut c, 0, vec![version(5, "первый", 10), reply(7, 5)]);
        assert_eq!(texts(&c), ["второй", "> Text второй"]);
        // прежнее событие, ответ истории и ответ на отправку
        c.on_server(&edit_event(5, "первый", 10));
        history(&mut c, 0, vec![version(5, "первый", 10)]);
        c.on_server(&ServerEvent::MessageCreated { message: reply(8, 5) });
        c.tx.send(Ev::Sent { channel: 1, generation: 0, local: 1, res: Ok(msg(5)) }).unwrap();
        assert!(c.next_event().is_none());
        assert_eq!(texts(&c), ["второй", "> Text второй", "> Text второй"]);
        // а более новый текст и цитату (событие пропущено) известная правка не портит
        let quote = ReplyQuote::Message { author: msg(5).author, kind: QuoteKind::Text, text: "третий".into(), edited_at: Some(30) };
        history(&mut c, 0, vec![version(5, "третий", 30), Message { quote: Some(quote), ..reply(7, 5) }]);
        c.on_server(&edit_event(5, "второй", 20));
        assert_eq!(texts(&c)[..2], ["третий", "> Text третий"]);
        // более новый текст в ленте не заменяется старым и без события
        history(&mut c, 0, vec![version(5, "второй с половиной", 25)]);
        assert_eq!(texts(&c)[0], "третий");
    }

    #[test]
    fn edits_are_forgotten_with_history() {
        for drop in [Chat::clear_history, Chat::forget_channel] {
            let (_rt, mut c) = server_chat();
            c.open(1);
            c.on_server(&edit_event(5, "тайна", 20));
            drop(&mut c, 1);
            c.on_server(&ServerEvent::MessageCreated { message: msg(5) });
            c.open(1);
            let generation = c.generation(1);
            history(&mut c, generation, vec![msg(5)]);
            assert_eq!(texts(&c), [msg(5).content]);
        }
    }

    #[test]
    fn edit_reaches_window() {
        let (_rt, mut c) = windowed();
        let id = win_ids(&c).unwrap()[0];
        c.on_server(&edit_event(id, "в окне", 10));
        assert_eq!(c.window.as_ref().unwrap().log.msgs[0].content, "в окне");
    }

    // ------------------------------------------------------------ правка своего сообщения

    /// Чат сервера на экране, я — человек 1: моё 5, мой стикер 6, чужое 7.
    fn own_messages() -> OnScreen {
        let mut s = OnScreen::new("", false);
        (s.chat.in_server, s.chat.me_id) = (true, 1);
        let mut other = msg(7);
        other.author.id = 2;
        history(&mut s.chat, 0, vec![msg(5), Message { sticker: Some("cat-hello".into()), ..msg(6) }, other]);
        s.frames();
        assert!(s.focused());
        s
    }

    /// То же, и открыта правка сообщения 5 с текстом `text`.
    fn editing(text: &str) -> OnScreen {
        let mut s = own_messages();
        s.chat.start_edit(1, &msg(5));
        s.chat.editing.as_mut().expect("правка открыта").text = text.into();
        s.frames();
        assert!(edit_focused(&s), "фокус в поле правки");
        s
    }

    fn edit_focused(s: &OnScreen) -> bool {
        s.chat.ctx.memory(|m| m.has_focus(Id::new(("edit", 5i64))))
    }

    fn edited(c: &mut Chat, mid: i64, res: ApiResult<Message>) {
        let saving = c.editing.iter().chain(c.parked.values()).find(|e| e.id == mid);
        let req = saving.map_or(0, |e| e.req);
        edited_req(c, mid, req, res);
    }

    fn edited_req(c: &mut Chat, mid: i64, req: u64, res: ApiResult<Message>) {
        c.tx.send(Ev::Edited { channel: 1, generation: 0, mid, req, res }).unwrap();
        assert!(c.next_event().is_none());
    }

    fn edit_text(c: &Chat) -> Option<(i64, &str, bool)> {
        c.editing.as_ref().map(|e| (e.id, e.text.as_str(), e.saving))
    }

    #[test]
    fn enter_with_modifier_does_not_save() {
        // курсор — после двух букв: там кончался прежний текст («m5»)
        for (mods, text) in [(Modifiers::SHIFT, "но\nвый"), (Modifiers::ALT, "новый")] {
            let mut s = editing("новый");
            s.mods = mods;
            s.frame(Some(Key::Enter));
            assert_eq!(edit_text(&s.chat), Some((5, text, false)), "{mods:?}");
        }
        let mut s = own_messages();
        s.mods = Modifiers::SHIFT;
        s.frame(Some(Key::ArrowUp));
        assert!(s.chat.editing.is_none(), "Shift+↑ — не правка");
    }

    #[test]
    fn modifier_released_in_same_frame_still_counts() {
        let mut s = editing("новый");
        (s.mods, s.released) = (Modifiers::SHIFT, true);
        s.frame(Some(Key::Enter));
        assert_eq!(edit_text(&s.chat).map(|e| e.2), Some(false), "Shift+Enter не сохраняет");
        let mut s = own_messages();
        (s.mods, s.released) = (Modifiers::SHIFT, true);
        s.frame(Some(Key::ArrowUp));
        assert!(s.chat.editing.is_none());
    }

    /// Правку открыли и не трогали, а сообщение изменили с другого ПК: новый текст не затирается.
    #[test]
    fn untouched_edit_does_not_restore_old_text() {
        let mut s = editing("m5");
        s.chat.on_server(&edit_event(5, "с другого ПК", 10));
        assert_eq!(edit_text(&s.chat), Some((5, "с другого ПК", false)));
        // изменение нашла сверка, события не было
        let fresh = version(5, "ещё новее", 20);
        merge(&mut s.chat.logs.get_mut(&1).unwrap().msgs, vec![fresh.clone()]);
        s.chat.start_edit(1, &fresh);
        assert_eq!(edit_text(&s.chat), Some((5, "ещё новее", false)));
        merge(&mut s.chat.logs.get_mut(&1).unwrap().msgs, vec![version(5, "самый новый", 30)]);
        s.frames();
        s.frame(Some(Key::Enter));
        assert!(s.chat.editing.is_none(), "нетронутая правка закрывается без запроса");
        // набранное не трогаем
        let mut s = editing("моё");
        s.chat.on_server(&edit_event(5, "с другого ПК", 10));
        assert_eq!(edit_text(&s.chat), Some((5, "моё", false)));
    }

    #[test]
    fn arrow_up_keeps_unsaved_edit() {
        // правка открыта, фокус в пустом поле ввода
        let mut s = editing("новый");
        s.chat.ctx.memory_mut(|m| m.request_focus(Id::new(("composer", 1i64))));
        s.frame(None);
        s.frame(Some(Key::ArrowUp));
        assert_eq!(edit_text(&s.chat), Some((5, "новый", false)));
        s.frames();
        assert!(edit_focused(&s), "вернулись в правку");
        // правка сохраняется
        s.frame(Some(Key::Enter));
        s.frames();
        s.frame(Some(Key::ArrowUp));
        assert_eq!(edit_text(&s.chat), Some((5, "новый", true)));
    }

    #[test]
    fn other_edit_does_not_lose_text() {
        let mut s = editing("первый");
        s.chat.start_edit(1, &msg(8));
        s.chat.editing.as_mut().unwrap().text = "второй".into();
        s.chat.start_edit(1, &msg(5));
        assert_eq!(edit_text(&s.chat), Some((5, "первый", false)));
        // сохраняется и не удалось, пока открыта другая
        s.frames();
        s.frame(Some(Key::Enter));
        s.chat.start_edit(1, &msg(8));
        assert_eq!(edit_text(&s.chat), Some((8, "второй", false)));
        edited(&mut s.chat, 5, Err(api_error("network")));
        s.chat.start_edit(1, &msg(5));
        assert_eq!(edit_text(&s.chat), Some((5, "первый", false)));
        assert!(s.chat.editing.as_ref().unwrap().error.is_some());
        // удалённое и пропавшее не хранится
        s.chat.start_edit(1, &msg(8));
        s.chat.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 5 });
        assert!(s.chat.parked.is_empty());
        s.chat.start_edit(1, &msg(7));
        assert!(!s.chat.parked.is_empty());
        s.chat.clear_history(1);
        assert!(s.chat.parked.is_empty() && s.chat.editing.is_none());
    }

    #[test]
    fn old_save_answer_is_ignored() {
        let mut s = editing("первый");
        s.frame(Some(Key::Enter));
        let old = s.chat.editing.as_ref().unwrap().req;
        edited_req(&mut s.chat, 5, old, Err(api_error("network")));
        s.frames();
        s.chat.editing.as_mut().unwrap().text = "второй".into();
        s.frame(Some(Key::Enter));
        assert_ne!(s.chat.editing.as_ref().unwrap().req, old);
        edited_req(&mut s.chat, 5, old, Ok(version(5, "первый", 10)));
        assert_eq!(edit_text(&s.chat), Some((5, "второй", true)));
    }

    /// Ошибка сохранения не забирает фокус у того, кто уже пишет дальше.
    #[test]
    fn failed_edit_does_not_steal_focus() {
        let mut s = editing("новый");
        s.frame(Some(Key::Enter));
        s.frames();
        s.chat.drafts.entry(1).or_default().text = "при".into();
        edited(&mut s.chat, 5, Err(api_error("network")));
        s.frames();
        assert!(s.focused() && !edit_focused(&s));
        assert!(s.chat.editing.as_ref().unwrap().error.is_some() && s.chat.notice.is_some());
        // и у другого поля приложения
        let mut s = editing("новый");
        s.frame(Some(Key::Enter));
        s.frames();
        s.chat.ctx.memory_mut(|m| m.request_focus(Id::new("поиск")));
        edited(&mut s.chat, 5, Err(api_error("network")));
        assert!(!s.chat.editing.as_ref().unwrap().focus);
    }

    #[test]
    fn only_own_text_can_be_edited() {
        let mut s = own_messages();
        let can = |c: &Chat| c.logs[&1].msgs.iter().filter(|m| c.can_edit(m)).map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(can(&s.chat), [5]);
        s.chat.rights.manage = true;
        assert_eq!(can(&s.chat), [5], "чужое нельзя и модератору");
        s.chat.rights.send = false;
        assert!(can(&s.chat).is_empty());
    }

    #[test]
    fn arrow_up_edits_last_own_message() {
        let mut s = own_messages();
        s.frame(Some(Key::ArrowUp));
        let e = s.chat.editing.as_ref().expect("правка открыта");
        assert_eq!((e.id, e.text.as_str()), (5, "m5"));
        s.frames();
        assert!(edit_focused(&s) && !s.focused());
    }

    #[test]
    fn arrow_up_is_left_alone() {
        let cases: [fn(&mut OnScreen); 5] = [
            |s| s.chat.drafts.entry(1).or_default().text = "черновик".into(),
            |s| s.chat.start_reply(1, &msg(5)),
            |s| s.window = true,
            |s| s.chat.emoji_menu = true,
            |s| s.chat.me_id = 3,
        ];
        for (i, case) in cases.into_iter().enumerate() {
            let mut s = own_messages();
            case(&mut s);
            s.frame(Some(Key::ArrowUp));
            assert!(s.chat.editing.is_none(), "{i}");
        }
    }

    #[test]
    fn escape_cancels_edit() {
        let mut s = editing("новый");
        assert!(s.chat.takes_escape(), "трансляция не выйдет из полного экрана");
        assert!(!s.frame(Some(Key::Escape)), "Esc поглощено");
        assert!(s.chat.editing.is_none());
        s.frames();
        assert!(s.focused() && !s.chat.takes_escape());
        assert_eq!(texts(&s.chat)[0], "m5");

        let open: [fn(&mut Chat); 4] = [|c| c.sticker_menu = true, |c| c.emoji_menu = true, |c| c.react_menu = Some(7), |c| c.lightbox = Some(50)];
        for (i, open) in open.into_iter().enumerate() {
            let mut s = editing("новый");
            open(&mut s.chat);
            s.frame(None);
            s.frame(Some(Key::Escape));
            assert!(s.chat.editing.is_some(), "{i}: сначала закрывается открытое поверх");
        }
        let mut s = editing("новый");
        s.window = true;
        s.frame(Some(Key::Escape));
        assert!(s.chat.editing.is_some(), "под окном");
    }

    #[test]
    fn enter_saves_edit() {
        let mut s = editing(" новый ");
        s.chat.drafts.entry(1).or_default().text = "черновик".into();
        s.frame(Some(Key::Enter));
        assert!(s.chat.editing.as_ref().unwrap().saving);
        s.frames();
        assert!(s.focused(), "дальше можно писать");
        assert_eq!((s.sent(), s.draft()), (0, "черновик"));
        edited(&mut s.chat, 5, Ok(version(5, "новый", 10)));
        assert!(s.chat.editing.is_none());
        assert_eq!(texts(&s.chat)[0], "новый");

        let mut s = editing(" m5 ");
        s.frame(Some(Key::Enter));
        assert!(s.chat.editing.is_none(), "текст прежний — просто закрыть");

        let mut s = editing("новый");
        s.window = true;
        s.frame(Some(Key::Enter));
        assert!(!s.chat.editing.as_ref().unwrap().saving, "под окном");
    }

    #[test]
    fn long_edit_is_not_sent() {
        let mut s = editing(&"я".repeat(limits::MESSAGE_MAX + 1));
        s.frame(Some(Key::Enter));
        let e = s.chat.editing.as_ref().unwrap();
        assert!(!e.saving && e.error.is_some());
    }

    #[test]
    fn empty_edit_asks_to_delete() {
        let mut s = editing(" ");
        s.frame(Some(Key::Enter));
        assert_eq!(s.chat.delete_confirm.as_ref().map(|d| d.1), Some(5));
        assert!(!s.chat.editing.as_ref().unwrap().saving);
        // передумали — снова в поле правки
        s.frames();
        s.frame(Some(Key::Escape));
        s.frames();
        assert!(s.chat.delete_confirm.is_none() && s.chat.editing.is_some() && edit_focused(&s));

        let mut s = own_messages();
        history(&mut s.chat, 0, vec![with_att(5, 50)]);
        s.chat.start_edit(1, &with_att(5, 50));
        s.chat.editing.as_mut().unwrap().text.clear();
        s.frames();
        s.frame(Some(Key::Enter));
        assert!(s.chat.delete_confirm.is_none() && s.chat.editing.as_ref().unwrap().saving, "вложение остаётся");
    }

    #[test]
    fn failed_edit_keeps_text() {
        let mut s = editing("новый");
        s.frame(Some(Key::Enter));
        edited(&mut s.chat, 5, Err(api_error("network")));
        let e = s.chat.editing.as_ref().unwrap();
        assert_eq!((e.text.as_str(), e.saving, e.error.as_deref()), ("новый", false, Some("ошибка")));
        s.frames();
        assert!(edit_focused(&s));
    }

    #[test]
    fn answer_does_not_touch_other_edit() {
        let mut s = editing("новый");
        s.frame(Some(Key::Enter));
        s.chat.start_edit(1, &msg(8));
        edited(&mut s.chat, 5, Ok(version(5, "новый", 10)));
        assert_eq!(s.chat.editing.as_ref().map(|e| e.id), Some(8));
        assert_eq!(texts(&s.chat)[0], "новый");
        edited(&mut s.chat, 5, Err(api_error("network")));
        assert!(s.chat.editing.as_ref().unwrap().error.is_none());
        assert!(s.chat.notice.is_some(), "об ошибке всё равно сказано");
    }

    #[test]
    fn edit_closes_with_message() {
        let close: [fn(&mut Chat); 4] = [
            |c| c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 5 }),
            |c| c.clear_history(1),
            |c| c.forget_channel(1),
            |c| c.reset(),
        ];
        for (i, close) in close.into_iter().enumerate() {
            let mut s = editing("новый");
            close(&mut s.chat);
            assert!(s.chat.editing.is_none(), "{i}");
        }
    }

    /// Строка с правкой рисуется и за экраном: иначе поле потеряет фокус.
    #[test]
    fn edited_row_is_always_drawn() {
        let mut s = tall_feed();
        s.chat.me_id = 1;
        let m = s.chat.logs[&1].msgs[2].clone();
        s.chat.start_edit(1, &m);
        s.frames();
        let focused = |s: &OnScreen| s.chat.ctx.memory(|x| x.has_focus(Id::new(("edit", m.id))));
        assert!(focused(&s));
        s.chat.logs.get_mut(&1).unwrap().scroll_to_bottom = true;
        s.frames();
        assert!(focused(&s));
    }

    #[test]
    fn edited_mark_is_shown() {
        for (text, narrow) in [("текст", false), ("текст 🔥\n\nещё", false), ("", false), ("длинный текст сообщения ".repeat(20).as_str(), true)] {
            let mut s = own_messages();
            if narrow {
                s.size.x = 320.0;
            }
            let mark = |s: &OnScreen| s.chat.ctx.read_response(Id::new(("edited", 5i64))).map(|r| r.rect);
            assert!(mark(&s).is_none());
            s.chat.on_server(&edit_event(5, text, 10));
            s.frames();
            let r = mark(&s).unwrap_or_else(|| panic!("нет пометки: {text}"));
            assert!(r.left() >= 0.0 && r.right() <= s.size.x, "{r}");
        }
    }

    // ------------------------------------------------------------ сверка после обрыва

    /// Канал 1 открыт, в нём `list`; связь восстановилась.
    fn reconnected(list: Vec<Message>) -> (tokio::runtime::Runtime, Chat) {
        let (rt, mut c) = server_chat();
        c.show_channel(1);
        history(&mut c, 0, list);
        c.on_server(&ServerEvent::Hello);
        (rt, c)
    }

    fn ranges(c: &Chat) -> Option<Vec<(i64, i64)>> {
        c.refreshes.get(&1).map(|r| r.ranges.clone())
    }

    fn refreshed(c: &mut Chat, res: ApiResult<Vec<Message>>) {
        let (generation, req) = (c.generation(1), c.refreshes.get(&1).map_or(0, |r| r.req));
        c.tx.send(Ev::Refresh { channel: 1, generation, req, res }).unwrap();
        assert!(c.next_event().is_none());
    }

    fn like(users: &[i64]) -> Vec<proto::Reaction> {
        vec![proto::Reaction { name: "+1".into(), users: users.to_vec() }]
    }

    #[test]
    fn refresh_applies_missed_changes() {
        let (_rt, mut c) = reconnected(vec![msg(4), msg(5), msg(6), reply(7, 5), reply(8, 6)]);
        assert_eq!(ranges(&c), Some(vec![(4, 8)]));
        c.on_server(&ServerEvent::MessageCreated { message: msg(9) });
        let quote = ReplyQuote::Message { author: msg(5).author, kind: QuoteKind::Text, text: "новый".into(), edited_at: Some(10) };
        let page = vec![
            msg(3),
            Message { reactions: like(&[2]), ..msg(4) },
            version(5, "новый", 10),
            Message { quote: Some(quote), ..reply(7, 5) },
            Message { quote: Some(ReplyQuote::Deleted), ..reply(8, 6) },
        ];
        refreshed(&mut c, Ok(page));
        assert_eq!(ids(&c), [4, 5, 7, 8, 9], "6 удалено, 3 не добавлено, новое 9 осталось");
        assert_eq!(c.logs[&1].msgs[0].reactions, like(&[2]));
        assert_eq!(texts(&c)[1..3], ["новый", "> Text новый"]);
        assert_eq!(c.logs[&1].msgs[3].quote, Some(ReplyQuote::Deleted));
        assert!(ranges(&c).is_none() && c.stale.is_empty(), "сверка закончена");
    }

    #[test]
    fn refresh_goes_page_by_page() {
        let (_rt, mut c) = reconnected(msgs(1000..1080));
        refreshed(&mut c, Ok(msgs((1029..1080).filter(|id| *id != 1050))));
        assert_eq!(ranges(&c), Some(vec![(1000, 1028)]));
        assert!(!ids(&c).contains(&1050));
        assert_eq!(ids(&c).len(), 79, "более старое ещё не сверено");
        refreshed(&mut c, Ok(msgs((979..1029).filter(|id| *id != 1000))));
        assert_eq!(ids(&c).first(), Some(&1001));
        assert!(ranges(&c).is_none());
    }

    #[test]
    fn refresh_keeps_newer_changes() {
        let (_rt, mut c) = reconnected(vec![msg(4), msg(5), msg(6), msg(7)]);
        c.on_server(&ServerEvent::ReactionsChanged { channel_id: 1, message_id: 4, reactions: like(&[3]) });
        c.react(1, 5, "+1".into(), true);
        c.on_server(&edit_event(6, "новый", 10));
        c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 7 });
        refreshed(&mut c, Ok(vec![msg(4), msg(5), msg(6), msg(7)]));
        assert_eq!(ids(&c), [4, 5, 6]);
        assert_eq!(c.logs[&1].msgs[0].reactions, like(&[3]));
        assert_eq!(c.logs[&1].msgs[1].reactions, like(&[9]));
        assert_eq!(texts(&c)[2], "новый");
    }

    /// Без READ_HISTORY сервер отдаёт пустую страницу: это не значит, что всё удалено.
    #[test]
    fn empty_refresh_page_is_not_deletion() {
        let (_rt, mut c) = reconnected(vec![msg(4), msg(5)]);
        c.start_reply(1, &msg(5));
        refreshed(&mut c, Ok(vec![]));
        assert!(!target(&c, 1).unwrap().2, "цель ответа не помечена удалённой");
        assert!(!c.logs[&1].loaded && c.logs[&1].loading && !c.known.contains_key(&1), "лента загружается заново");
        assert!(ranges(&c).is_none());
        let generation = c.generation(1);
        history(&mut c, generation, vec![msg(4), msg(5)]);
        assert_eq!(ids(&c), [4, 5]);
    }

    #[test]
    fn hidden_channel_is_refreshed_when_shown() {
        let (_rt, mut c) = server_chat();
        c.show_channel(1);
        history(&mut c, 0, vec![msg(5)]);
        c.show_channel(2);
        c.on_server(&ServerEvent::Resync);
        assert!(ranges(&c).is_none() && c.stale.contains(&1));
        c.show_channel(1);
        assert_eq!(ranges(&c), Some(vec![(5, 5)]));
        // сбой: сама не повторяется, но канал остаётся несверенным
        refreshed(&mut c, Err(api_error("network")));
        c.show_channel(1);
        assert!(ranges(&c).is_none());
        c.show_channel(2);
        c.show_channel(1);
        assert!(ranges(&c).is_some());
        c.clear_history(1);
        assert!(ranges(&c).is_none() && !c.stale.contains(&1), "сверять больше нечего");
    }

    #[test]
    fn only_last_refresh_counts() {
        let (_rt, mut c) = reconnected(vec![msg(4), msg(5)]);
        let old = c.refreshes[&1].req;
        c.on_server(&ServerEvent::Hello);
        c.tx.send(Ev::Refresh { channel: 1, generation: 0, req: old, res: Ok(vec![msg(4)]) }).unwrap();
        assert!(c.next_event().is_none());
        assert_eq!(ids(&c), [4, 5]);
        refreshed(&mut c, Ok(vec![msg(4)]));
        assert_eq!(ids(&c), [4]);
    }

    /// Лента внизу и после сверки следует за новыми сообщениями.
    #[test]
    fn refresh_keeps_feed_at_bottom() {
        for catch_up in [true, false] {
            let mut s = tall_feed();
            s.chat.on_server(&ServerEvent::Hello);
            let mut page: Vec<Message> = (1150..1200).map(tall).collect();
            page[0].reactions = like(&[2]);
            page[49].reactions = like(&[2]);
            refreshed(&mut s.chat, Ok(page));
            if catch_up {
                let sync = s.chat.logs[&1].sync;
                let res = Ok((1200..1210).map(tall).collect());
                s.chat.tx.send(Ev::History { channel: 1, generation: 0, mode: Mode::After(sync), res }).unwrap();
                assert!(s.chat.next_event().is_none());
            }
            s.frames();
            s.chat.on_server(&ServerEvent::MessageCreated { message: tall(1300) });
            s.frames();
            let st = egui::scroll_area::State::load(&s.chat.ctx, s.chat.feed_id.unwrap()).unwrap();
            let low = s.chat.logs[&1].last_content_h - st.offset.y;
            assert!(low <= s.size.y, "до низа ленты далеко ({catch_up}): {low}");
            assert!(s.chat.logs[&1].place.is_none());
        }
    }

    /// Лента начата заново (новое поколение) — сверка не теряется.
    #[test]
    fn refresh_survives_restart_of_log() {
        let (_rt, mut c) = windowed();
        c.on_server(&ServerEvent::Hello);
        let old = c.refreshes[&1].req;
        c.restart_log(1, 1040);
        assert!(c.next_event().is_none());
        assert_ne!(c.refreshes[&1].req, old);
        assert!(ranges(&c).unwrap().contains(&(475, 525)), "окно сверяется");
        // канал не открыт — сверится при открытии
        c.shown = Some(2);
        c.restart_log(1, 1045);
        assert!(c.next_event().is_none());
        assert!(ranges(&c).is_none() && c.stale.contains(&1));
    }

    /// После сверки в ленте почти ничего не осталось — более старое всё равно загружается.
    #[test]
    fn short_or_empty_feed_loads_older() {
        let shown = |list: Vec<Message>| {
            let mut s = OnScreen::new("", false);
            history(&mut s.chat, 0, msgs(1000..1050));
            s.frames();
            s.chat.on_server(&ServerEvent::Hello);
            refreshed(&mut s.chat, Ok(list));
            let log = s.chat.logs.get_mut(&1).unwrap();
            assert!(!log.reached_start);
            (log.loading, log.solid, log.scroll_to_bottom) = (false, None, false);
            s.frames();
            s.frames();
            s
        };
        let s = shown(msgs((951..1000).chain([1049])));
        assert_eq!(ids(&s.chat), [1049]);
        assert!(s.chat.logs[&1].loading_older);
        let s = shown(msgs(950..1000));
        assert!(ids(&s.chat).is_empty() && s.chat.logs[&1].loading);
    }

    #[test]
    fn empty_refresh_page_keeps_edit() {
        let (_rt, mut c) = reconnected(msgs(1000..1080));
        c.start_edit(1, &msg(1060));
        c.editing.as_mut().unwrap().text = "другой".into();
        c.start_edit(1, &msg(1070));
        c.editing.as_mut().unwrap().text = "новый".into();
        refreshed(&mut c, Ok(msgs(1030..1080)));
        refreshed(&mut c, Ok(vec![]));
        assert!(!c.logs[&1].loaded, "загружается заново");
        assert_eq!(edit_text(&c), Some((1070, "новый", false)));
        assert!(c.parked.contains_key(&1060));
    }

    /// Страница, запрошенная до переподключения, могла устареть.
    #[test]
    fn page_from_old_connection_is_refreshed() {
        let (_rt, mut c) = reconnected(msgs(1000..1050));
        let conn = c.conn;
        refreshed(&mut c, Ok(msgs(1000..1050)));
        assert!(ranges(&c).is_none());
        c.tx.send(Ev::PageDone { channel: 1, conn }).unwrap();
        assert!(c.next_event().is_none() && ranges(&c).is_none(), "запрошена уже после");
        c.tx.send(Ev::PageDone { channel: 1, conn: conn.wrapping_sub(1) }).unwrap();
        assert!(c.next_event().is_none());
        assert!(ranges(&c).is_some());
        c.shown = Some(2);
        c.refreshes.clear();
        c.tx.send(Ev::PageDone { channel: 1, conn: conn.wrapping_sub(1) }).unwrap();
        assert!(c.next_event().is_none());
        assert!(ranges(&c).is_none() && c.stale.contains(&1));
    }

    /// Каждый запрос страницы сообщает, при каком подключении он отправлен (запрос сюда не доходит и сразу падает).
    #[test]
    fn page_requests_report_connection() {
        let (rt, mut c) = server_chat();
        c.conn = 7;
        c.fetch(1, Mode::Latest);
        let got = rt.block_on(async {
            for _ in 0..500 {
                tokio::time::sleep(Duration::from_millis(20)).await;
                let got: Vec<Ev> = c.rx.try_iter().collect();
                if !got.is_empty() {
                    return got;
                }
            }
            Vec::new()
        });
        assert!(matches!(got[..], [Ev::History { .. }, Ev::PageDone { channel: 1, conn: 7 }]), "{}", got.len());
    }

    #[test]
    fn merge_keeps_newer_quote() {
        let quote = |text: &str, at| Some(ReplyQuote::Message { author: msg(5).author, kind: QuoteKind::Text, text: text.into(), edited_at: at });
        let with = |quote| Message { quote, ..reply(7, 5) };
        let cases = [
            (quote("новый", Some(10)), quote("старый", None), quote("новый", Some(10))),
            (quote("старый", None), quote("новый", Some(10)), quote("новый", Some(10))),
            (Some(ReplyQuote::Deleted), quote("старый", Some(10)), Some(ReplyQuote::Deleted)),
            (quote("старый", None), None, None),
            (None, quote("текст", None), quote("текст", None)),
        ];
        for (old, new, want) in cases {
            let mut list = vec![with(old)];
            merge(&mut list, vec![with(new)]);
            assert_eq!(list[0].quote, want);
        }
    }

    #[test]
    fn refresh_covers_window() {
        let (_rt, mut c) = windowed();
        c.shown = Some(1);
        let win = win_ids(&c).unwrap();
        let (first, last) = (win[0], win[win.len() - 1]);
        c.on_server(&ServerEvent::Hello);
        assert!(ranges(&c).unwrap().contains(&(first, last)));
        while ranges(&c).is_some_and(|r| r.last() != Some(&(first, last))) {
            let (low, high) = *ranges(&c).unwrap().last().unwrap();
            refreshed(&mut c, Ok(msgs(low.max(high - 49)..high + 1)));
        }
        refreshed(&mut c, Ok(msgs((last - 49..last + 1).filter(|id| *id != last - 1).chain([first - 1]).collect::<std::collections::BTreeSet<_>>())));
        assert!(!win_ids(&c).unwrap().contains(&(last - 1)));
    }

    /// Чат сервера на экране с целью ответа (сообщение 5).
    fn replying(text: &str) -> OnScreen {
        let mut s = OnScreen::new(text, false);
        (s.chat.in_server, s.chat.me_id) = (true, 9);
        history(&mut s.chat, 0, vec![msg(5)]);
        s.chat.start_reply(1, &msg(5));
        s.frames();
        assert!(s.focused());
        s
    }

    #[test]
    fn escape_cancels_reply_last() {
        let mut s = replying(":hea");
        let id = Id::new(("composer", 1i64));
        let mut st = egui::text_edit::TextEditState::load(&s.chat.ctx, id).unwrap_or_default();
        st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(4))));
        st.store(&s.chat.ctx, id);
        s.frame(Some(Key::ArrowDown));
        assert_eq!(s.chat.suggest_sel, 1, "подсказки открыты");
        assert!(!s.frame(Some(Key::Escape)), "первое Esc поглощено");
        assert!(s.chat.suggest_hidden.is_some() && target(&s.chat, 1).is_some(), "закрылась только подсказка");
        assert!(s.focused());
        assert!(!s.frame(Some(Key::Escape)), "второе тоже");
        assert_eq!((target(&s.chat, 1), s.draft()), (None, ":hea"));
        s.frame(None);
        assert!(s.focused(), "фокус остался в поле");

        // сначала закрывается то, что открыто поверх
        let open: [fn(&mut Chat); 6] = [
            |c| c.sticker_menu = true,
            |c| c.emoji_menu = true,
            |c| c.gif_menu = true,
            |c| c.msg_menu = Some((5, pos2(300.0, 200.0))),
            |c| c.react_menu = Some(5),
            |c| c.lightbox = Some(50),
        ];
        for (i, open) in open.into_iter().enumerate() {
            let mut s = replying("текст");
            open(&mut s.chat);
            s.frame(None);
            s.frame(Some(Key::Escape));
            let c = &s.chat;
            assert!(target(c, 1).is_some(), "{i}: ответ не отменён");
            assert!(!c.sticker_menu && !c.emoji_menu && !c.gif_menu, "{i}: панель закрыта");
            assert!(c.msg_menu.is_none() && c.react_menu.is_none() && c.lightbox.is_none(), "{i}: меню закрыто");
        }
        // под окном и без фокуса в поле
        let mut s = replying("текст");
        s.window = true;
        s.frame(Some(Key::Escape));
        assert!(target(&s.chat, 1).is_some());
        let mut s = replying("текст");
        s.chat.ctx.memory_mut(|m| m.request_focus(Id::new("другое поле")));
        s.frame(Some(Key::Escape));
        assert!(target(&s.chat, 1).is_some());
    }

    /// Меню и карточки вне чата: Esc закрывает их, а ответ остаётся — в каком бы порядке они ни рисовались.
    #[test]
    fn escape_goes_to_other_menus_first() {
        for before in [true, false] {
            let mut s = replying("текст");
            s.popup = Some(before);
            egui::Popup::open_id(&s.chat.ctx, Id::new("test-popup"));
            s.frame(None);
            assert!(egui::Popup::is_any_open(&s.chat.ctx), "меню открыто");
            s.frame(Some(Key::Escape));
            assert!(target(&s.chat, 1).is_some(), "меню до чата: {before}");
            s.frames();
            assert!(!egui::Popup::is_any_open(&s.chat.ctx), "меню закрылось");
            s.frame(Some(Key::Escape));
            assert!(target(&s.chat, 1).is_none(), "следующее Esc отменяет ответ");
        }
    }

    /// Увеличенная трансляция в звонке ЛС обрабатывает Esc раньше чата и должна знать, что оно его.
    #[test]
    fn chat_claims_escape_in_advance() {
        let mut s = replying("текст");
        assert!(s.chat.takes_escape());
        s.window = true;
        s.frame(None);
        assert!(!s.chat.takes_escape(), "под окном");
        s.window = false;
        s.frames();
        assert!(s.chat.takes_escape());
        // чат больше не рисуется (полный экран)
        for _ in 0..3 {
            let mut out = s.chat.ctx.clone().run_ui(Default::default(), |_| {});
            out.textures_delta.clear();
        }
        assert!(!s.chat.takes_escape());
        s.frames();
        s.frame(Some(Key::Escape));
        s.frame(None);
        assert!(target(&s.chat, 1).is_none() && !s.chat.takes_escape(), "ответа нет — Esc не наше");
    }

    /// Меню сообщения, строка которого не рисуется, закрывается, а не забирает Esc невидимым.
    #[test]
    fn hidden_message_menus_close() {
        let open = |c: &mut Chat, id| {
            c.msg_menu = Some((id, pos2(300.0, 200.0)));
            c.react_menu = Some(id);
            c.react_picker = Some((id, Rect::from_min_size(pos2(300.0, 200.0), vec2(30.0, 24.0))));
        };
        let closed = |c: &Chat| c.msg_menu.is_none() && c.react_menu.is_none() && c.react_picker.is_none();
        let (_rt, mut c) = server_chat();
        c.show_channel(1);
        open(&mut c, 5);
        c.show_channel(1);
        assert!(!closed(&c));
        c.show_channel(2);
        assert!(closed(&c), "другой канал");
        let mut s = tall_feed();
        open(&mut s.chat, 1000);
        s.frames();
        assert!(closed(&s.chat), "строка далеко за экраном");
        open(&mut s.chat, 1199);
        s.frame(None);
        assert!(s.chat.msg_menu.is_some(), "видимая строка — меню остаётся");
    }

    #[test]
    fn reply_breaks_group_and_height_is_stable() {
        let mut heights = Vec::new();
        let quote = reply(6, 5).quote;
        for quote in [quote, Some(ReplyQuote::Deleted), None] {
            let mut s = OnScreen::new("", false);
            let answer = Message { created_at: 60, quote, ..reply(6, 5) };
            history(&mut s.chat, 0, vec![msg(5), answer, Message { created_at: 120, ..msg(7) }]);
            s.frames();
            let h = &s.chat.logs[&1].heights;
            assert!(!h[&6].key.grouped, "над ответом всегда имя");
            assert!(h[&7].key.grouped, "следующее обычное продолжает группу");
            heights.push(h[&6].h);
        }
        assert!(heights[0] == heights[1] && heights[1] == heights[2], "{heights:?}");
    }

    #[test]
    fn reply_bar_fits_narrow() {
        let bar = |name: &str| {
            let mut s = replying("");
            s.size = vec2(320.0, 560.0);
            s.chat.drafts.get_mut(&1).unwrap().reply.as_mut().unwrap().author.name = name.into();
            s.frames();
            let rect = |id: &str| s.chat.ctx.read_response(Id::new((id, 1i64))).unwrap_or_else(|| panic!("нет {id}")).rect;
            (rect("reply-bar"), rect("reply-ping"), rect("reply-close"))
        };
        let (row, ping, close) = bar(&"Ш".repeat(64));
        assert!(row.contains_rect(ping) && row.contains_rect(close) && !ping.intersects(close), "{row} {ping} {close}");
        assert!(row.left() >= 0.0 && row.right() <= 320.0, "{row}");
        assert_eq!(row.size(), bar("Аня").0.size());
    }

    // ------------------------------------------------------------ переход к сообщению и окно

    fn win_ids(c: &Chat) -> Option<Vec<i64>> {
        c.window.as_ref().map(|w| w.log.msgs.iter().map(|m| m.id).collect())
    }

    fn msgs(ids: impl IntoIterator<Item = i64>) -> Vec<Message> {
        ids.into_iter().map(msg).collect()
    }

    /// Основная лента 1: сообщения 1000–1049, раньше есть ещё.
    fn recent() -> (tokio::runtime::Runtime, Chat) {
        let (rt, mut c) = server_chat();
        c.show_channel(1);
        history(&mut c, 0, msgs(1000..1050));
        c.logs.get_mut(&1).unwrap().scroll_to_bottom = false;
        (rt, c)
    }

    /// Ответ на последний переход.
    fn around(c: &mut Chat, res: ApiResult<Vec<Message>>) {
        let j = c.jump.as_ref().expect("переход не запрошен");
        let ev = Ev::Around { channel: j.channel, generation: c.generation(j.channel), req: j.req, res };
        c.tx.send(ev).unwrap();
        assert!(c.next_event().is_none());
    }

    /// Страница открытого окна.
    fn page(c: &mut Chat, side: Side, res: ApiResult<Vec<Message>>) {
        let w = c.window.as_ref().expect("окна нет");
        let ev = Ev::WinPage { channel: w.channel, generation: c.generation(w.channel), req: w.req, side, res };
        c.tx.send(ev).unwrap();
        assert!(c.next_event().is_none());
    }

    /// Открыто окно 475–525 вокруг сообщения 500.
    fn windowed() -> (tokio::runtime::Runtime, Chat) {
        let (rt, mut c) = recent();
        c.jump_to(1, 500);
        around(&mut c, Ok(msgs(475..=525)));
        (rt, c)
    }

    #[test]
    fn jump_inside_list_does_not_request() {
        let (_rt, mut c) = recent();
        c.jump_to(1, 1010);
        assert!(c.jump.is_none() && c.window.is_none());
        assert!(matches!(c.logs[&1].place, Some(Place::Center(1010))));
        let (_rt, mut c) = windowed();
        c.jump_to(1, 480);
        assert!(c.jump.is_none());
        assert!(matches!(c.window.as_ref().unwrap().log.place, Some(Place::Center(480))));
    }

    #[test]
    fn jump_from_window_to_main_closes_window() {
        let (_rt, mut c) = windowed();
        c.jump_to(1, 1010);
        assert!(c.window.is_none() && c.jump.is_none());
        assert!(matches!(c.logs[&1].place, Some(Place::Center(1010))));
    }

    #[test]
    fn jump_opens_window() {
        let (_rt, mut c) = recent();
        c.jump_to(1, 500);
        assert!(c.window.is_none() && !c.is_away(1), "до ответа видна прежняя лента");
        let mut list = msgs(475..=525);
        list[30] = reply(505, 490);
        around(&mut c, Ok(list));
        assert_eq!(win_ids(&c), Some((475..=525).collect()));
        assert_eq!(ids(&c), (1000..1050).collect::<Vec<_>>());
        assert!(c.is_away(1) && !c.is_away(2));
        assert!(matches!(c.window.as_ref().unwrap().log.place, Some(Place::Center(500))));
        let log = &c.window.as_ref().unwrap().log;
        assert!(log.loaded && !log.reached_start);

        c.on_server(&ServerEvent::MessageCreated { message: reply(1050, 490) });
        assert_eq!((win_ids(&c).unwrap().len(), ids(&c).len()), (51, 51), "новое — только в основную ленту");
        let fire = vec![proto::Reaction { name: "fire".into(), users: vec![2] }];
        c.on_server(&ServerEvent::ReactionsChanged { channel_id: 1, message_id: 500, reactions: fire.clone() });
        c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 490 });
        let find = |c: &Chat, id| c.message(1, id).cloned();
        assert_eq!(find(&c, 500).unwrap().reactions, fire);
        assert!(find(&c, 490).is_none());
        assert_eq!(find(&c, 505).unwrap().quote, Some(ReplyQuote::Deleted), "в окне");
        assert_eq!(find(&c, 1050).unwrap().quote, Some(ReplyQuote::Deleted), "в основной ленте");
        c.react(1, 500, "fire".into(), true);
        assert_eq!(find(&c, 500).unwrap().reactions[0].users, [2, 9], "своя реакция видна сразу и в окне");
    }

    #[test]
    fn last_jump_wins() {
        let (_rt, mut c) = recent();
        c.jump_to(1, 500);
        let first = c.jump.as_ref().unwrap().req;
        c.jump_to(1, 300);
        c.tx.send(Ev::Around { channel: 1, generation: 0, req: first, res: Ok(msgs(475..=525)) }).unwrap();
        assert!(c.next_event().is_none());
        assert!(c.window.is_none(), "ответ прежнего перехода отброшен");
        around(&mut c, Ok(msgs(275..=325)));
        assert_eq!(win_ids(&c), Some((275..=325).collect()));

        let leave: [fn(&mut Chat); 4] = [|c| c.show_channel(2), |c| c.return_to_latest(1), |c| c.clear_history(1), |c| c.forget_channel(1)];
        for (i, leave) in leave.into_iter().enumerate() {
            // окно открыто и запрошен ещё один переход
            let (_rt, mut c) = windowed();
            c.jump_to(1, 300);
            let (req, win, generation) = (c.jump.as_ref().unwrap().req, c.window.as_ref().unwrap().req, c.generation(1));
            leave(&mut c);
            assert!(c.window.is_none() && c.jump.is_none() && !c.is_away(1), "{i}");
            c.tx.send(Ev::Around { channel: 1, generation, req, res: Ok(msgs(275..=325)) }).unwrap();
            c.tx.send(Ev::WinPage { channel: 1, generation, req: win, side: Side::Older, res: Ok(msgs(400..450)) }).unwrap();
            c.tx.send(Ev::WinLatest { channel: 1, generation, req: win, res: Ok(msgs(2000..2050)) }).unwrap();
            assert!(c.next_event().is_none());
            assert!(c.window.is_none() && !c.is_away(1), "{i}: поздний ответ ничего не открыл");
            assert!(ids(&c).iter().all(|id| (1000..1050).contains(id)), "{i}");
        }
    }

    #[test]
    fn jump_errors_keep_feed() {
        for (code, text) in [("not_found", "Сообщение не найдено"), ("network", "Не удалось открыть сообщение")] {
            for open in [false, true] {
                let (_rt, mut c) = if open { windowed() } else { recent() };
                let before = (win_ids(&c), ids(&c), c.is_away(1));
                c.jump_to(1, 300);
                around(&mut c, Err(api_error(code)));
                assert_eq!(c.notice.as_ref().map(|n| n.0.as_str()), Some(text));
                assert_eq!((win_ids(&c), ids(&c), c.is_away(1)), before);
                assert!(c.jump.is_none() && c.logs[&1].place.is_none() && !c.logs[&1].scroll_to_bottom);
            }
        }
        // удалили, пока шёл запрос
        let (_rt, mut c) = recent();
        c.jump_to(1, 500);
        c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 500 });
        around(&mut c, Ok(msgs(475..=525)));
        assert!(c.window.is_none() && !c.is_away(1));
        assert_eq!(c.notice.as_ref().map(|n| n.0.as_str()), Some("Сообщение не найдено"));
    }

    #[test]
    fn window_merges_without_gap() {
        // обычная догрузка вниз
        let (_rt, mut c) = windowed();
        page(&mut c, Side::Newer, Ok(msgs(526..576)));
        assert_eq!(win_ids(&c), Some((475..576).collect()));
        page(&mut c, Side::Older, Ok(msgs(425..475)));
        assert_eq!(win_ids(&c), Some((425..576).collect()));
        page(&mut c, Side::Newer, Ok(msgs(951..=1000)));
        assert!(c.window.is_none() && c.is_away(1), "режим остаётся до низа ленты");
        assert_eq!(ids(&c), (425..576).chain(951..1050).collect::<Vec<_>>());
        assert!(!c.logs[&1].reached_start);

        // страница перехода сразу пересеклась с лентой
        let (_rt, mut c) = recent();
        c.jump_to(1, 990);
        around(&mut c, Ok(msgs(980..=1015)));
        assert!(c.window.is_none() && c.is_away(1));
        assert_eq!(ids(&c), (980..1050).collect::<Vec<_>>());
        assert!(c.logs[&1].reached_start, "старше цели меньше 25 — это начало истории");
        assert!(matches!(c.logs[&1].place, Some(Place::Center(990))));
    }

    #[test]
    fn window_checks_tail_before_merge() {
        // всё между окном и концом истории удалили: страница неполная, а пересечения нет
        let tail = || {
            let (rt, mut c) = windowed();
            page(&mut c, Side::Newer, Ok(msgs(526..530)));
            assert!(c.window.as_ref().unwrap().tail, "сначала проверка");
            let (req, generation) = (c.window.as_ref().unwrap().req, c.generation(1));
            c.tx.send(Ev::WinLatest { channel: 1, generation, req, res: Ok(msgs(1010..1060)) }).unwrap();
            assert!(c.next_event().is_none());
            assert!(c.window.is_some() && c.window.as_ref().unwrap().loading_newer, "повторный запрос новее окна");
            assert_eq!(ids(&c), (1000..1060).collect::<Vec<_>>());
            (rt, c)
        };
        let (_rt, mut c) = tail();
        page(&mut c, Side::Newer, Ok(vec![]));
        assert!(c.window.is_none());
        assert_eq!(ids(&c), (475..530).chain(1000..1060).collect::<Vec<_>>());
        // повторная страница полная и до ленты не достала — пропуск возможен
        let (_rt, mut c) = tail();
        page(&mut c, Side::Newer, Ok(msgs(530..580)));
        assert_eq!(win_ids(&c), Some((475..580).collect()));
        assert!(!c.window.as_ref().unwrap().tail && !c.window.as_ref().unwrap().loading_newer);
        // последние сообщения целиком новее ленты: между ними может быть пропуск — лента заменяется
        let (_rt, mut c) = windowed();
        page(&mut c, Side::Newer, Ok(vec![]));
        let req = c.window.as_ref().unwrap().req;
        c.tx.send(Ev::WinLatest { channel: 1, generation: 0, req, res: Ok(msgs(2000..2050)) }).unwrap();
        assert!(c.next_event().is_none());
        assert_eq!(ids(&c), (2000..2050).collect::<Vec<_>>());
        assert!(!c.logs[&1].reached_start);
    }

    #[test]
    fn window_page_error_waits_for_retry() {
        let (_rt, mut c) = windowed();
        for side in [Side::Newer, Side::Older] {
            c.fetch_window(side);
            page(&mut c, side, Err(api_error("network")));
        }
        let w = c.window.as_ref().unwrap();
        assert!(w.newer_error.is_some() && w.log.error.is_some() && !w.loading_newer && !w.log.loading_older);
        assert!(!w.wants(Side::Newer) && !w.wants(Side::Older), "сама не повторяет");
        c.fetch_window(Side::Newer);
        let w = c.window.as_ref().unwrap();
        assert!(w.newer_error.is_none() && w.loading_newer && w.log.error.is_some() && !w.log.loading_older, "только эта сторона");
        // сбой проверки хвоста: повтор начинает с обычной страницы
        let (_rt, mut c) = windowed();
        page(&mut c, Side::Newer, Ok(vec![]));
        let req = c.window.as_ref().unwrap().req;
        c.tx.send(Ev::WinLatest { channel: 1, generation: 0, req, res: Err(api_error("network")) }).unwrap();
        assert!(c.next_event().is_none());
        let w = c.window.as_ref().unwrap();
        assert!(w.newer_error.is_some() && !w.loading_newer && !w.tail);
    }

    #[test]
    fn own_send_returns_to_latest() {
        let sends: [fn(&mut Chat); 4] = [
            |c| {
                c.drafts.entry(1).or_default().text = "x".into();
                c.send(1);
            },
            |c| c.send_sticker(1, "cat-hello"),
            |c| c.send_gif(1, "http://gif".into()),
            |c| {
                let local = c.logs[&1].outbox[0].local;
                c.retry(1, local);
            },
        ];
        for (i, send) in sends.into_iter().enumerate() {
            let (_rt, mut c) = recent();
            c.send_sticker(1, "cat-hello");
            c.jump_to(1, 500);
            around(&mut c, Ok(msgs(475..=525)));
            c.logs.get_mut(&1).unwrap().scroll_to_bottom = false;
            send(&mut c);
            assert!(c.window.is_none() && !c.is_away(1) && c.logs[&1].scroll_to_bottom, "{i}");
        }
        // ответ на прежнюю отправку не уводит со старого места
        let (_rt, mut c) = recent();
        c.send_sticker(1, "cat-hello");
        let local = c.logs[&1].outbox[0].local;
        c.jump_to(1, 1010);
        c.logs.get_mut(&1).unwrap().scroll_to_bottom = false;
        c.tx.send(Ev::Sent { channel: 1, generation: 0, local, res: Ok(msg(1050)) }).unwrap();
        assert!(c.next_event().is_none());
        assert!(c.is_away(1) && !c.logs[&1].scroll_to_bottom);
    }

    /// После обрыва дочитка идёт от последнего подтверждённого сообщения, а не от нового, пришедшего раньше неё.
    #[test]
    fn catch_up_continues_from_solid_part() {
        let after = |c: &mut Chat, sync, res| {
            c.tx.send(Ev::History { channel: 1, generation: 0, mode: Mode::After(sync), res }).unwrap();
            assert!(c.next_event().is_none());
        };
        let (_rt, mut c) = recent();
        c.on_server(&ServerEvent::Hello);
        let sync = c.logs[&1].sync;
        assert_eq!(c.logs[&1].solid, Some(1049));
        c.on_server(&ServerEvent::MessageCreated { message: msg(1300) });
        after(&mut c, sync, Ok(msgs(1050..1100)));
        assert_eq!(c.logs[&1].solid, Some(1099), "следующая страница — после 1099, а не после 1300");
        after(&mut c, sync, Err(api_error("network")));
        assert_eq!(c.logs[&1].solid, Some(1099), "сбой границу не сдвигает");
        // связь снова оборвалась: граница та же, ответ прежней дочитки не подходит
        c.on_server(&ServerEvent::Hello);
        assert_eq!(c.logs[&1].solid, Some(1099));
        after(&mut c, sync, Ok(vec![]));
        assert_eq!(c.logs[&1].solid, Some(1099));
        let sync = c.logs[&1].sync;
        after(&mut c, sync, Ok(msgs(1100..1120)));
        assert_eq!(c.logs[&1].solid, None);
    }

    /// Окно внутри пропуска основной ленты не сливается с ней, пока не дошло до конца истории.
    #[test]
    fn window_inside_gap_is_not_merged() {
        let (_rt, mut c) = recent();
        c.on_server(&ServerEvent::Hello);
        c.on_server(&ServerEvent::MessageCreated { message: msg(1300) });
        c.jump_to(1, 1290);
        around(&mut c, Ok(msgs(1265..=1315)));
        assert!(c.window.is_some(), "окно достало до 1300, но между 1049 и 1265 пропуск");
        // конец истории: последние сообщения новее непрерывной части — лента заменяется ими и сливается с окном
        page(&mut c, Side::Newer, Ok(msgs(1316..1320)));
        let (req, generation) = (c.window.as_ref().unwrap().req, c.generation(1));
        c.tx.send(Ev::WinLatest { channel: 1, generation, req, res: Ok(msgs(1270..1320)) }).unwrap();
        assert!(c.next_event().is_none());
        page(&mut c, Side::Newer, Ok(vec![]));
        assert!(c.window.is_none());
        assert_eq!(ids(&c), (1265..1320).collect::<Vec<_>>(), "старая часть за пропуском загрузится снова");
        assert!(!c.logs[&1].reached_start && c.logs[&1].solid.is_none());
        // окно пересеклось с непрерывной частью — сливается сразу, граница остаётся
        let (_rt, mut c) = recent();
        c.on_server(&ServerEvent::Hello);
        c.on_server(&ServerEvent::MessageCreated { message: msg(1300) });
        c.jump_to(1, 990);
        around(&mut c, Ok(msgs(965..=1015)));
        assert!(c.window.is_none());
        assert_eq!(c.logs[&1].solid, Some(1049));
    }

    /// Ленту заменили последними сообщениями: ответы на её прежние запросы вернули бы пропуск.
    #[test]
    fn replaced_feed_ignores_old_responses() {
        let (_rt, mut c) = windowed();
        c.fetch(1, Mode::Older);
        page(&mut c, Side::Newer, Ok(vec![]));
        let req = c.window.as_ref().unwrap().req;
        c.tx.send(Ev::WinLatest { channel: 1, generation: 0, req, res: Ok(msgs(2000..2050)) }).unwrap();
        c.tx.send(Ev::History { channel: 1, generation: 0, mode: Mode::Older, res: Ok(msgs(950..1000)) }).unwrap();
        assert!(c.next_event().is_none());
        assert_eq!(ids(&c), (2000..2050).collect::<Vec<_>>());
        let l = &c.logs[&1];
        assert!(!l.loading && !l.loading_older, "можно загружать снова");
        page(&mut c, Side::Newer, Ok(msgs(1990..2010)));
        assert!(c.window.is_none(), "окно по-прежнему догружается");
    }

    #[test]
    fn empty_window_closes() {
        let (_rt, mut c) = recent();
        c.jump_to(1, 500);
        around(&mut c, Ok(msgs(500..=501)));
        c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 500 });
        assert!(c.window.is_some());
        c.on_server(&ServerEvent::MessageDeleted { channel_id: 1, message_id: 501 });
        assert!(c.window.is_none() && !c.is_away(1));
    }

    /// Сообщение высотой в 1–6 строк.
    fn tall(id: i64) -> Message {
        Message { content: vec!["строка"; (id % 6 + 1) as usize].join("\n"), ..msg(id) }
    }

    /// На экране последние сообщения 1000–1199 разной высоты.
    fn tall_feed() -> OnScreen {
        let mut s = OnScreen::new("", false);
        history(&mut s.chat, 0, (1000..1200).map(tall).collect());
        for _ in 0..3 {
            s.frames();
        }
        s
    }

    impl OnScreen {
        fn log(&self) -> &Log {
            self.chat.window.as_ref().map_or_else(|| &self.chat.logs[&1], |w| &w.log)
        }

        /// Низ строки относительно верха ленты.
        fn bottom_of(&self, id: i64) -> f32 {
            let log = self.log();
            let (first, bottom) = log.visible.expect("лента ещё не показана");
            let sum = |from: i64, to: i64| log.msgs.iter().filter(|m| m.id > from && m.id <= to).map(|m| log.heights[&m.id].h).sum::<f32>();
            if id >= first { bottom + sum(first, id) } else { bottom - sum(id, first) }
        }

        fn view_h(&self) -> f32 {
            self.size.y - self.chat.composer_h
        }

        fn scroll_to(&mut self, offset: f32) {
            let id = self.chat.feed_id.unwrap();
            let mut st = egui::scroll_area::State::load(&self.chat.ctx, id).unwrap();
            st.offset.y = offset;
            st.store(&self.chat.ctx, id);
            self.frames();
        }

        fn offset(&self) -> f32 {
            egui::scroll_area::State::load(&self.chat.ctx, self.chat.feed_id.unwrap()).unwrap().offset.y
        }
    }

    fn assert_centered(s: &OnScreen, id: i64) {
        let (bottom, h) = (s.bottom_of(id), s.log().heights[&id].h);
        assert!(bottom - h >= 0.0 && bottom <= s.view_h(), "{id} видно целиком: {}..{bottom} из {}", bottom - h, s.view_h());
        assert!((bottom - h / 2.0 - s.view_h() / 2.0).abs() <= 40.0, "{id} по центру: {}..{bottom} из {}", bottom - h, s.view_h());
    }

    #[test]
    fn jump_centers_unseen_row() {
        let mut s = tall_feed();
        s.chat.jump_to(1, 1050);
        s.frames();
        assert_centered(&s, 1050);
        assert!(s.chat.is_away(1) && s.log().place.is_none());
        assert!(matches!(s.chat.flash, Some((1050, _))), "подсветка");
        // цель в новом окне: ни одна строка ещё не рисовалась
        s.chat.jump_to(1, 500);
        around(&mut s.chat, Ok((475..=525).map(tall).collect()));
        s.frames();
        assert_centered(&s, 500);
        // ширина изменилась, прежние высоты не подходят
        let mut s = tall_feed();
        s.size.x = 500.0;
        s.chat.jump_to(1, 1100);
        s.frames();
        assert_centered(&s, 1100);
    }

    #[test]
    fn window_paging_keeps_position() {
        let mut s = tall_feed();
        s.chat.jump_to(1, 500);
        around(&mut s.chat, Ok((475..=525).map(tall).collect()));
        s.frames();
        let check = |s: &mut OnScreen, what: &str, side, list: Vec<Message>| {
            let before = s.bottom_of(500);
            page(&mut s.chat, side, Ok(list));
            s.frames();
            let after = s.bottom_of(500);
            assert!((before - after).abs() <= 1.0, "{what}: было {before}, стало {after}");
        };
        check(&mut s, "сверху", Side::Older, (425..475).map(tall).collect());
        check(&mut s, "снизу", Side::Newer, (526..576).map(tall).collect());
        assert!(s.chat.window.is_some());
        check(&mut s, "слияние", Side::Newer, (951..=1000).map(tall).collect());
        assert!(s.chat.window.is_none() && s.chat.is_away(1));
        // новое сообщение внизу старое место не сдвигает
        let before = s.bottom_of(500);
        s.chat.on_server(&ServerEvent::MessageCreated { message: tall(1200) });
        s.frames();
        assert!((before - s.bottom_of(500)).abs() <= 1.0);
    }

    /// Внизу окна «К последним сообщениям» не закрывает «Повторить».
    #[test]
    fn latest_button_does_not_cover_retry() {
        for width in [880.0, 500.0, 320.0] {
            let mut s = tall_feed();
            s.size.x = width;
            s.chat.jump_to(1, 500);
            around(&mut s.chat, Ok((475..=525).map(tall).collect()));
            s.frames();
            s.chat.window.as_mut().unwrap().newer_error = Some("Сервер не ответил вовремя. Проверьте интернет.".into());
            s.frames();
            s.scroll_to(1e6);
            let retry = s.chat.ctx.data(|d| d.get_temp::<f32>(Id::new("page-error"))).expect("ошибка показана");
            let button = s.chat.ctx.memory(|m| m.area_rect(Id::new("chat-to-latest"))).expect("кнопка показана");
            assert!(retry <= button.top(), "ширина {width}: низ «Повторить» {retry}, верх кнопки {}", button.top());
        }
    }

    #[test]
    fn away_ends_only_at_main_bottom() {
        let mut s = tall_feed();
        // обычная прокрутка вверх режим не включает
        s.scroll_to(2000.0);
        assert!(!s.chat.is_away(1));
        // цель у самого низа: после перехода лента внизу
        s.chat.jump_to(1, 1199);
        s.frames();
        assert!(!s.chat.is_away(1));
        // низ окна режим не выключает
        s.chat.jump_to(1, 500);
        around(&mut s.chat, Ok((475..=525).map(tall).collect()));
        s.frames();
        s.scroll_to(1e6);
        assert!(s.chat.window.is_some() && s.chat.is_away(1));
        // переход в основной ленте: не у низа — включён, у низа — выключается
        s.chat.jump_to(1, 1050);
        s.frames();
        assert!(s.chat.window.is_none() && s.chat.is_away(1));
        s.scroll_to(s.offset() + 300.0);
        assert!(s.chat.is_away(1));
        s.scroll_to(1e6);
        assert!(!s.chat.is_away(1));
        // кнопка: сразу вниз
        s.chat.jump_to(1, 1050);
        s.frames();
        let up = s.offset();
        s.chat.return_to_latest(1);
        s.frames();
        assert!(!s.chat.is_away(1) && s.offset() > up + 1000.0);
        assert!(s.bottom_of(1199) <= s.view_h());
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

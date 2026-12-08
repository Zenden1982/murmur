//! Состояние поиска сообщений, запросы и подсветка совпадений.

use std::{ops::Range, sync::mpsc};

use eframe::egui::{self, RichText, Ui, vec2};
use egui_phosphor::regular as ph;
use proto::{Channel, Message, PublicUser, SearchResults, limits};

use crate::api::{Api, ApiResult};
use crate::{chat::Chat, kit, markup, markup_ui, model::Model, people::People, theme as t};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Has {
    Image,
    File,
    Link,
}

impl Has {
    const ALL: [Self; 3] = [Self::Image, Self::File, Self::Link];

    fn label(self) -> &'static str {
        match self {
            Self::Image => "картинка",
            Self::File => "файл",
            Self::Link => "ссылка",
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::File => "file",
            Self::Link => "link",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chip {
    From(i64, String),
    In(i64, String),
    Has(Has),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterKind {
    From,
    In,
    Has,
}

impl FilterKind {
    fn prefix(self) -> &'static str {
        match self {
            Self::From => "от:",
            Self::In => "в:",
            Self::Has => "есть:",
        }
    }
}

impl Chip {
    fn kind(&self) -> FilterKind {
        match self {
            Self::From(..) => FilterKind::From,
            Self::In(..) => FilterKind::In,
            Self::Has(_) => FilterKind::Has,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Order {
    #[default]
    New,
    Old,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Idle,
    Loading,
    Done(SearchResults),
    Failed(String),
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Server(i64),
    Dm(i64),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchParams {
    pub q: String,
    pub author: Option<i64>,
    pub channel: Option<i64>,
    pub has: Vec<Has>,
    pub order: Order,
    pub offset: u32,
}

impl SearchParams {
    pub(crate) fn query(&self, channel: Option<i64>) -> Vec<(&'static str, String)> {
        let order = match self.order {
            Order::New => "new",
            Order::Old => "old",
        };
        let mut query = vec![
            ("q", self.q.clone()),
            ("order", order.into()),
            ("offset", self.offset.to_string()),
        ];
        if let Some(author) = self.author {
            query.push(("author", author.to_string()));
        }
        if let Some(channel) = channel {
            query.push(("channel", channel.to_string()));
        }
        if !self.has.is_empty() {
            query.push((
                "has",
                self.has
                    .iter()
                    .map(|has| has.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
            ));
        }
        query
    }
}

#[derive(Default)]
pub struct Search {
    pub open: bool,
    chips: Vec<Chip>,
    pub text: String,
    order: Order,
    /// Номер страницы с нуля.
    pub page: u32,
    pub status: Status,
    pub selected: Option<i64>,
    scope: Option<Scope>,
    suggestion: usize,
    revision: u64,
    submitted: Option<SearchParams>,
    pending: Option<mpsc::Receiver<ApiResult<SearchResults>>>,
    changes: Vec<(i64, i64, Option<String>)>,
    /// Страница опустела из-за удалений или потери доступа — перечитать её (см. `refetch`).
    stale: bool,
}

impl Search {
    pub fn chips(&self) -> &[Chip] {
        &self.chips
    }

    pub fn order(&self) -> Order {
        self.order
    }

    pub fn prefix(&self) -> Option<(FilterKind, &str)> {
        let tail = self.text.rsplit(char::is_whitespace).next()?;
        let (prefix, value) = tail.split_once(':')?;
        let kind = match prefix {
            "от" => FilterKind::From,
            "в" => FilterKind::In,
            "есть" => FilterKind::Has,
            _ => return None,
        };
        Some((kind, value))
    }

    pub fn add_chip(&mut self, chip: Chip) {
        let kind = chip.kind();
        if self.prefix().is_some_and(|(prefix, _)| prefix == kind) {
            let start = self
                .text
                .trim_end_matches(|ch: char| !ch.is_whitespace())
                .len();
            self.text.truncate(start);
        }

        match self.chips.iter().position(|old| match (&chip, old) {
            (Chip::From(..), Chip::From(..)) | (Chip::In(..), Chip::In(..)) => true,
            _ => old == &chip,
        }) {
            Some(index) if self.chips[index] == chip => return,
            Some(index) => self.chips[index] = chip,
            None => self.chips.push(chip),
        }
        self.filters_changed();
    }

    pub fn pop_chip(&mut self) -> Option<Chip> {
        if !self.text.is_empty() {
            return None;
        }
        self.remove_chip(self.chips.len().checked_sub(1)?)
    }

    pub fn remove_chip(&mut self, index: usize) -> Option<Chip> {
        if index >= self.chips.len() {
            return None;
        }
        let chip = self.chips.remove(index);
        self.filters_changed();
        Some(chip)
    }

    pub fn set_order(&mut self, order: Order) {
        if self.order != order {
            self.order = order;
            self.filters_changed();
        }
    }

    fn filters_changed(&mut self) {
        self.page = 0;
        self.status = Status::Idle;
        self.submitted = None;
        self.pending = None;
        self.changes.clear();
        self.stale = false;
    }

    pub fn params(&self) -> SearchParams {
        let mut params = SearchParams {
            q: self.text.trim().to_owned(),
            order: self.order,
            offset: self.page.saturating_mul(limits::SEARCH_PAGE),
            ..Default::default()
        };
        for chip in &self.chips {
            match chip {
                Chip::From(id, _) => params.author = Some(*id),
                Chip::In(id, _) => params.channel = Some(*id),
                Chip::Has(has) => params.has.push(*has),
            }
        }
        params
    }

    /// Каждый запрос получает свой канал, поэтому ответы предыдущих запросов сбрасываются вместе с приёмником.
    pub fn submit(
        &mut self,
        api: &Api,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
        scope: Scope,
    ) {
        let mut params = self.params();
        if matches!(scope, Scope::Dm(_)) {
            params.channel = None;
        }
        if params.q.is_empty()
            && params.author.is_none()
            && params.channel.is_none()
            && params.has.is_empty()
        {
            return;
        }
        self.send(api, rt, ctx, scope, params);
    }

    fn send(
        &mut self,
        api: &Api,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
        scope: Scope,
        params: SearchParams,
    ) {
        let (tx, rx) = mpsc::channel();
        self.revision += 1;
        self.open = true;
        self.changes.clear();
        self.stale = false;
        self.submitted = Some(params.clone());
        self.pending = Some(rx);
        self.status = Status::Loading;
        let (api, ctx) = (api.clone(), ctx.clone());
        rt.spawn(async move {
            let result = match scope {
                Scope::Server(id) => api.search_server(id, &params).await,
                Scope::Dm(id) => api.search_dm(id, &params).await,
            };
            if tx.send(result).is_ok() {
                ctx.request_repaint();
            }
        });
    }

    /// Вызывать в UI при обработке событий кадра.
    pub fn on_result(&mut self) {
        self.status = match self.pending.as_ref().map(mpsc::Receiver::try_recv) {
            Some(Ok(Ok(results))) => Status::Done(results),
            Some(Ok(Err(err))) if err.code == "http_404" => Status::Unsupported,
            Some(Ok(Err(err))) => Status::Failed(err.explain()),
            Some(Err(mpsc::TryRecvError::Disconnected)) => Status::Failed("Поиск прерван.".into()),
            _ => return,
        };
        self.pending = None;
        for (channel, id, content) in std::mem::take(&mut self.changes) {
            if let Some(content) = content {
                self.on_edited(channel, id, &content);
            } else {
                self.on_deleted(channel, id);
            }
        }
    }

    pub fn on_deleted(&mut self, channel: i64, id: i64) {
        if self.pending.is_some() {
            self.changes.push((channel, id, None));
        }
        if let Status::Done(results) = &mut self.status
            && let Some(index) = results
                .messages
                .iter()
                .position(|msg| msg.channel_id == channel && msg.id == id)
        {
            results.messages.remove(index);
            results.total = results.total.saturating_sub(1);
            self.check_stale();
        }
        if self.selected == Some(id) {
            self.selected = None;
        }
    }

    pub fn on_edited(&mut self, channel: i64, id: i64, content: &str) {
        if self.pending.is_some() {
            self.changes.push((channel, id, Some(content.to_owned())));
        }
        if let Status::Done(results) = &mut self.status
            && let Some(msg) = results
                .messages
                .iter_mut()
                .find(|msg| msg.channel_id == channel && msg.id == id)
        {
            msg.content = content.to_owned();
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn set_scope(&mut self, ctx: &egui::Context, scope: Option<Scope>) {
        if self.scope != scope {
            self.close(ctx);
            self.reset();
            self.scope = scope;
        }
    }

    pub fn close(&mut self, ctx: &egui::Context) {
        self.open = false;
        ctx.memory_mut(|m| m.surrender_focus(field_id()));
    }

    pub fn escape(&mut self, ui: &Ui) {
        if (self.open || ui.memory(|m| m.has_focus(field_id())))
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.close(ui.ctx());
        }
    }

    pub fn focus(&mut self, ctx: &egui::Context) {
        self.suggestion = 0;
        ctx.memory_mut(|m| m.request_focus(field_id()));
    }

    /// Доступ к каналу пропал: убрать его карточки, остальные остаются. Ответ в пути отфильтрует `panel`.
    pub fn forget_channel(&mut self, channel: i64) {
        if let Status::Done(results) = &mut self.status {
            let before = results.messages.len();
            results.messages.retain(|msg| msg.channel_id != channel);
            let removed = (before - results.messages.len()) as u32;
            results.total = results.total.saturating_sub(removed);
            self.check_stale();
        }
    }

    fn check_stale(&mut self) {
        if let Status::Done(results) = &self.status
            && results.messages.is_empty()
            && (results.total > 0 || self.page > 0)
        {
            self.stale = true;
        }
    }

    /// Номер страницы для перечитывания опустевшей: та же или последняя оставшаяся.
    fn stale_page(&mut self) -> Option<u32> {
        if !std::mem::take(&mut self.stale) || self.pending.is_some() {
            return None;
        }
        let Status::Done(results) = &self.status else {
            return None;
        };
        Some(
            self.page.min(
                results
                    .total
                    .div_ceil(limits::SEARCH_PAGE)
                    .saturating_sub(1),
            ),
        )
    }

    /// Вызывать после `on_result`: опустевшая страница перечитывается с отправленными параметрами.
    pub fn refetch(&mut self, api: &Api, rt: &tokio::runtime::Handle, ctx: &egui::Context) {
        if let (Some(page), Some(scope)) = (self.stale_page(), self.scope) {
            self.repeat(SearchAct::Page(page), api, rt, ctx, scope);
        }
    }
}

pub const PANEL_WIDTH: f32 = 340.0;
const FIELD_WIDTH: f32 = 200.0;
const FIELD_EXPANDED: f32 = 300.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchAct {
    Jump { channel: i64, message: i64 },
    Page(u32),
    Sort(Order),
    Retry,
    Close,
}

impl Search {
    pub fn repeat(
        &mut self,
        act: SearchAct,
        api: &Api,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
        scope: Scope,
    ) {
        let Some(params) = self.repeat_params(act) else {
            return;
        };
        self.send(api, rt, ctx, scope, params);
    }

    fn repeat_params(&mut self, act: SearchAct) -> Option<SearchParams> {
        let mut params = self.submitted.clone()?;
        match act {
            SearchAct::Sort(order) => self.set_order(order),
            SearchAct::Page(page) => self.page = page,
            SearchAct::Retry => {}
            _ => return None,
        }
        params.order = self.order();
        params.offset = self.page.saturating_mul(limits::SEARCH_PAGE);
        Some(params)
    }
}

fn field_id() -> egui::Id {
    egui::Id::new("message-search-field")
}

enum Suggestion<'a> {
    Filter(FilterKind, &'static str),
    Person(&'a PublicUser),
    Channel(&'a Channel),
    Has(Has),
}

fn suggestions<'a>(
    search: &Search,
    scope: Scope,
    users: &[&'a PublicUser],
    channels: &[&'a Channel],
) -> (&'static str, Vec<Suggestion<'a>>) {
    if let Some((kind, value)) = search.prefix() {
        let value = value.to_lowercase();
        let matches = |name: &str| name.to_lowercase().contains(&value);
        return match kind {
            FilterKind::From => (
                "Участники",
                users
                    .iter()
                    .copied()
                    .filter(|u| matches(u.shown_name()) || matches(&u.name))
                    .map(Suggestion::Person)
                    .collect(),
            ),
            FilterKind::In if matches!(scope, Scope::Server(_)) => (
                "Каналы",
                channels
                    .iter()
                    .copied()
                    .filter(|ch| {
                        ch.name
                            .to_lowercase()
                            .contains(value.trim_start_matches('#'))
                    })
                    .map(Suggestion::Channel)
                    .collect(),
            ),
            FilterKind::Has => (
                "Есть",
                Has::ALL
                    .into_iter()
                    .filter(|has| matches(has.label()))
                    .map(Suggestion::Has)
                    .collect(),
            ),
            FilterKind::In => ("", Vec::new()),
        };
    }
    if search.text.trim().is_empty() && search.chips().is_empty() {
        let mut list = vec![Suggestion::Filter(FilterKind::From, "пользователь")];
        if matches!(scope, Scope::Server(_)) {
            list.push(Suggestion::Filter(FilterKind::In, "канал"));
        }
        list.push(Suggestion::Filter(
            FilterKind::Has,
            "картинка, файл, ссылка",
        ));
        ("Фильтры", list)
    } else {
        ("", Vec::new())
    }
}

fn choose(search: &mut Search, choice: &Suggestion<'_>, ctx: &egui::Context) {
    match choice {
        Suggestion::Filter(kind, _) => {
            search.text.clear();
            search.text.push_str(kind.prefix());
        }
        Suggestion::Person(u) => search.add_chip(Chip::From(u.id, u.shown_name().to_owned())),
        Suggestion::Channel(ch) => search.add_chip(Chip::In(ch.id, ch.name.clone())),
        Suggestion::Has(has) => search.add_chip(Chip::Has(*has)),
    }
    search.suggestion = 0;
    if let Some(mut state) = egui::TextEdit::load_state(ctx, field_id()) {
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(
                egui::text::CCursor::new(search.text.chars().count()),
            )));
        state.store(ctx, field_id());
    }
    ctx.memory_mut(|m| m.request_focus(field_id()));
    ctx.request_repaint();
}

/// Возвращает true, когда пользователь отправляет введённый запрос.
pub fn field(
    ui: &mut Ui,
    search: &mut Search,
    scope: Scope,
    people: &People,
    users: &[&PublicUser],
    channels: &[&Channel],
) -> bool {
    use egui::{Key, Modifiers};

    let id = field_id();
    let popup_id = id.with("filters");
    let had_focus = ui.memory(|m| m.has_focus(id));
    let (_, choices) = suggestions(search, scope, users, channels);
    let mut enter = false;
    let mut direction = 0;
    let mut pop_chip = false;
    if had_focus {
        let at_start = search.text.is_empty()
            || egui::TextEdit::load_state(ui.ctx(), id)
                .and_then(|state| state.cursor.char_range())
                .is_some_and(|range| {
                    range.is_empty() && range.primary.index == egui::text::CharIndex(0)
                });
        ui.input_mut(|i| {
            enter = i.consume_key(Modifiers::NONE, Key::Enter);
            if !choices.is_empty() {
                direction = i32::from(i.consume_key(Modifiers::NONE, Key::ArrowDown))
                    - i32::from(i.consume_key(Modifiers::NONE, Key::ArrowUp));
            }
            pop_chip = at_start
                && !search.chips().is_empty()
                && i.consume_key(Modifiers::NONE, Key::Backspace);
        });
    }
    if pop_chip && search.pop_chip().is_none() {
        search.remove_chip(search.chips().len() - 1);
    }
    let width = if search.chips().is_empty() {
        FIELD_WIDTH
    } else {
        FIELD_EXPANDED
    };
    let width = width.min(ui.available_width());
    let p = t::p();
    let frame = egui::Frame::new()
        .fill(p.surface)
        .corner_radius(kit::R_ROW)
        .inner_margin(egui::Margin::symmetric(
            kit::PAD.round() as i8,
            (kit::PAD / 2.0) as i8,
        ))
        .stroke(egui::Stroke::new(
            1.0,
            if had_focus { p.accent } else { p.border },
        ));
    let field = ui
        .allocate_ui_with_layout(
            vec2(width, 20.0 + frame.total_margin().sum().y),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                frame.show(ui, |ui| {
                    ui.set_width((width - frame.total_margin().sum().x).max(0.0));
                    ui.spacing_mut().item_spacing.x = kit::GAP / 2.0;
                    ui.spacing_mut().interact_size.y = 20.0;
                    let icon = ui.add(
                        egui::Label::new(RichText::new(ph::MAGNIFYING_GLASS).color(p.text_muted))
                            .sense(egui::Sense::click()),
                    );
                    if icon.clicked() {
                        ui.memory_mut(|m| m.request_focus(id));
                    }
                    if !search.chips().is_empty() {
                        chips(ui, search, id);
                    }
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut search.text)
                            .id(id)
                            .frame(egui::Frame::NONE)
                            .margin(egui::Margin::ZERO)
                            .desired_width(ui.available_width())
                            .min_size(vec2(0.0, 20.0))
                            .font(t::font(13.5))
                            .hint_text(RichText::new("Поиск").color(p.text_faint))
                            .char_limit(limits::SEARCH_QUERY_MAX)
                            .event_filter(egui::EventFilter {
                                horizontal_arrows: true,
                                vertical_arrows: true,
                                escape: true,
                                ..Default::default()
                            }),
                    );
                    if response.changed() || response.gained_focus() {
                        search.suggestion = 0;
                    }
                    response
                })
            },
        )
        .inner;
    let pressing_popup = ui.ctx().read_response(popup_id).is_some_and(|popup| {
        ui.input(|i| {
            i.pointer.any_down()
                && i.pointer
                    .hover_pos()
                    .is_some_and(|pos| popup.rect.contains(pos))
        })
    });
    let (title, choices) = suggestions(search, scope, users, channels);
    if !choices.is_empty() && (field.inner.has_focus() || had_focus || pressing_popup) {
        let len = choices.len();
        search.suggestion = (search.suggestion.min(len - 1) as isize + direction as isize)
            .rem_euclid(len as isize) as usize;
        if enter {
            choose(search, &choices[search.suggestion], ui.ctx());
            return false;
        }
        let popup = egui::Popup::new(
            popup_id,
            ui.ctx().clone(),
            field.response.rect,
            ui.layer_id(),
        )
        .align(egui::RectAlign::BOTTOM_END)
        .gap(kit::GAP / 2.0)
        .frame(
            egui::Frame::popup(ui.style())
                .fill(p.surface)
                .corner_radius(kit::R_ROW)
                .inner_margin((kit::PAD / 2.0) as i8)
                .stroke(egui::Stroke::new(1.0, p.border)),
        )
        .show(|ui| {
            ui.set_width(FIELD_EXPANDED - kit::PAD);
            ui.spacing_mut().item_spacing.y = kit::GAP / 3.0;
            ui.spacing_mut().interact_size.y = 28.0;
            kit::group_label(ui, title);
            let mut clicked = None;
            let mut rows = |ui: &mut Ui| {
                for (n, choice) in choices.iter().enumerate() {
                    let response = suggestion_row(ui, people, choice, n == search.suggestion);
                    if n == search.suggestion && direction != 0 {
                        response.scroll_to_me(None);
                    }
                    if response.clicked() {
                        clicked = Some(n);
                    }
                }
            };
            if choices.len() <= 5 {
                rows(ui);
            } else {
                ui.allocate_ui(vec2(ui.available_width(), 184.0), |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(184.0)
                        .show(ui, rows);
                });
            }
            clicked
        });
        if let Some(n) = popup.and_then(|shown| shown.inner) {
            choose(search, &choices[n], ui.ctx());
        } else if pressing_popup {
            field.inner.request_focus();
        }
        return false;
    }
    if enter && (!search.text.trim().is_empty() || !search.chips().is_empty()) {
        field.inner.surrender_focus();
        search.page = 0;
        return true;
    }
    false
}

fn chips(ui: &mut Ui, search: &mut Search, id: egui::Id) {
    let p = t::p();
    let max = (ui.available_width() - 72.0).max(32.0);
    let mut remove = None;
    egui::ScrollArea::horizontal()
        .max_width(max)
        .auto_shrink([true, true])
        .stick_to_right(true)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                for (n, chip) in search.chips().iter().enumerate() {
                    let value = match chip {
                        Chip::From(_, name) => name.clone(),
                        Chip::In(_, name) => format!("#{name}"),
                        Chip::Has(has) => has.label().to_owned(),
                    };
                    let mut text = egui::text::LayoutJob::default();
                    text.append(
                        chip.kind().prefix(),
                        0.0,
                        egui::TextFormat::simple(t::semibold(12.5), p.accent_text),
                    );
                    text.append(
                        &format!(" {value}  ×"),
                        0.0,
                        egui::TextFormat::simple(t::font(12.5), p.text),
                    );
                    let button = egui::Button::new(text)
                        .fill(p.accent_soft)
                        .stroke(egui::Stroke::NONE)
                        .corner_radius(kit::R_ROW)
                        .min_size(vec2(0.0, 20.0));
                    if ui
                        .add(button)
                        .on_hover_text(format!("Убрать {} {value}", chip.kind().prefix()))
                        .clicked()
                    {
                        remove = Some(n);
                    }
                }
            });
        });
    if let Some(n) = remove {
        search.remove_chip(n);
        ui.memory_mut(|m| m.request_focus(id));
    }
}

fn suggestion_row(
    ui: &mut Ui,
    people: &People,
    choice: &Suggestion<'_>,
    active: bool,
) -> egui::Response {
    let p = t::p();
    let mut frame = egui::Frame::new()
        .corner_radius(kit::R_ROW)
        .inner_margin(egui::Margin::symmetric((kit::PAD / 2.0) as i8, 0))
        .begin(ui);
    frame.content_ui.horizontal(|ui| {
        ui.set_min_width(ui.available_width());
        ui.set_min_height(28.0);
        match choice {
            Suggestion::Filter(kind, description) => {
                ui.label(
                    RichText::new(kind.prefix())
                        .font(t::semibold(13.5))
                        .color(p.accent_text),
                );
                ui.label(
                    RichText::new(*description)
                        .font(t::font(13.5))
                        .color(p.text_muted),
                );
            }
            Suggestion::Person(user) => {
                let (rect, _) = ui.allocate_exact_size(vec2(20.0, 20.0), egui::Sense::hover());
                people.paint(ui.painter(), rect.center(), 10.0, user, 0.0, false);
                ui.add(
                    egui::Label::new(RichText::new(user.shown_name()).font(t::font(13.5)))
                        .truncate(),
                );
            }
            Suggestion::Channel(ch) => {
                ui.add(
                    egui::Label::new(RichText::new(format!("#{}", ch.name)).font(t::font(13.5)))
                        .truncate(),
                );
            }
            Suggestion::Has(has) => {
                ui.label(RichText::new(has.label()).font(t::font(13.5)));
            }
        }
    });
    let response = frame.allocate_space(ui).interact(egui::Sense::click());
    if active || response.hovered() {
        frame.frame.fill = p.row_active;
    }
    frame.paint(ui);
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub fn panel(
    ui: &mut Ui,
    search: &Search,
    scope: Scope,
    model: &Model,
    people: &People,
    chat: &mut Chat,
) -> Option<SearchAct> {
    let p = t::p();
    ui.spacing_mut().item_spacing.y = kit::GAP;
    let mut act = None;
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), 30.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let total = match &search.status {
                Status::Done(results) => format!("Найдено: {}", results.total),
                _ => "Поиск".to_owned(),
            };
            ui.label(RichText::new(total).font(t::bold(15.0)));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if kit::icon_button(ui, ph::X, kit::IconState::Normal, "Закрыть поиск (Esc)")
                    .clicked()
                {
                    act = Some(SearchAct::Close);
                }
                if search.submitted.is_some() && !matches!(search.status, Status::Unsupported) {
                    let mut order = search.order();
                    let label = |order| match order {
                        Order::New => "Сначала новые",
                        Order::Old => "Сначала старые",
                    };
                    egui::ComboBox::from_id_salt("search-order")
                        .width(124.0)
                        .selected_text(
                            RichText::new(label(order))
                                .font(t::font(12.5))
                                .color(p.text_muted),
                        )
                        .show_ui(ui, |ui| {
                            for item in [Order::New, Order::Old] {
                                ui.selectable_value(&mut order, item, label(item));
                            }
                        });
                    if order != search.order() {
                        act = Some(SearchAct::Sort(order));
                    }
                }
            });
        },
    );
    if act.is_some() {
        return act;
    }

    match &search.status {
        Status::Idle => {
            ui.label(RichText::new("Введите запрос или выберите фильтры").color(p.text_muted));
        }
        Status::Loading => {
            ui.spinner();
        }
        Status::Failed(error) => {
            ui.label(RichText::new(error).color(p.danger_text));
            if kit::button(ui, kit::ButtonKind::Secondary, "Повторить", None).clicked() {
                act = Some(SearchAct::Retry);
            }
        }
        Status::Unsupported => {
            ui.label(
                RichText::new("Сервер не поддерживает поиск — нужно обновление сервера")
                    .color(p.text_muted),
            );
        }
        Status::Done(results) => {
            let pages = results.total.div_ceil(limits::SEARCH_PAGE);
            if results.messages.is_empty() {
                ui.label(RichText::new("Ничего не нашлось").font(t::bold(15.0)));
                ui.label(RichText::new("Проверьте запрос и фильтры").color(p.text_muted));
            }
            let footer = if pages > 1 || search.page > 0 {
                26.0 + kit::GAP
            } else {
                0.0
            };
            egui::ScrollArea::vertical()
                .id_salt(("search-results", search.revision))
                .max_height((ui.available_height() - footer).max(0.0))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for msg in &results.messages {
                        let channel = match scope {
                            Scope::Server(server) => {
                                let Some((_, ch)) = model.channel_place(msg.channel_id) else {
                                    continue;
                                };
                                if ch.server_id != server || !can_search_channel(model, ch) {
                                    continue;
                                }
                                format!("#{}", ch.name)
                            }
                            Scope::Dm(id) if msg.channel_id == id => "Личные сообщения".to_owned(),
                            Scope::Dm(_) => continue,
                        };
                        ui.push_id(msg.id, |ui| {
                            if result_card(
                                ui,
                                msg,
                                &channel,
                                &results.terms,
                                search.selected == Some(msg.id),
                                &mut CardContext {
                                    scope,
                                    model,
                                    people,
                                    chat,
                                },
                            ) {
                                act = Some(SearchAct::Jump {
                                    channel: msg.channel_id,
                                    message: msg.id,
                                });
                            }
                        });
                    }
                });
            if footer > 0.0 {
                act = pagination(ui, search.page, pages)
                    .map(SearchAct::Page)
                    .or(act);
            }
        }
    }
    act
}

pub fn can_search_channel(model: &Model, ch: &Channel) -> bool {
    ch.kind == proto::ChannelKind::Text
        && model.can_in(
            model.current(ch),
            proto::perm::VIEW_CHANNEL | proto::perm::READ_HISTORY,
        )
}

struct CardContext<'a> {
    scope: Scope,
    model: &'a Model,
    people: &'a People,
    chat: &'a mut Chat,
}

fn result_card(
    ui: &mut Ui,
    msg: &Message,
    channel: &str,
    terms: &[String],
    selected: bool,
    cx: &mut CardContext<'_>,
) -> bool {
    // Регистрируем фон под кнопкой и текстом, чтобы они получали клик первыми.
    let card = ui.scope_builder(egui::UiBuilder::new().sense(egui::Sense::click()), |ui| {
        result_card_body(ui, msg, channel, terms, selected, cx)
    });
    let (go, click) = card.inner;
    let jump = should_jump(go || card.response.clicked(), click.as_ref());
    crate::chat::message_click(&mut cx.chat.spoilers, msg.id, click);
    jump
}

fn result_card_body(
    ui: &mut Ui,
    msg: &Message,
    channel: &str,
    terms: &[String],
    selected: bool,
    cx: &mut CardContext<'_>,
) -> (bool, Option<markup_ui::Click>) {
    let p = t::p();
    let mut frame = egui::Frame::new()
        .fill(p.bg)
        .corner_radius(kit::R_ROW)
        .inner_margin(egui::Margin::same((kit::PAD / 1.5) as i8))
        .stroke(egui::Stroke::new(
            1.0,
            if selected { p.accent } else { p.border },
        ))
        .begin(ui);
    let ui_content = &mut frame.content_ui;
    ui_content.set_width(ui_content.available_width());
    ui_content.spacing_mut().item_spacing = vec2(kit::GAP, kit::GAP / 2.0);
    ui_content.spacing_mut().interact_size.y = 22.0;
    let go = ui_content
        .horizontal(|ui| {
            // Резервируем правый край под «Перейти», даже если имя канала длинное.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let go = ui
                    .add(
                        egui::Button::new(
                            RichText::new("Перейти")
                                .font(t::font(11.5))
                                .color(p.accent_text),
                        )
                        .fill(p.surface_2)
                        .stroke(egui::Stroke::NONE)
                        .corner_radius(kit::R_ROW),
                    )
                    .clicked();
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.scope(|ui| {
                        ui.set_max_width(ui.available_width() * 0.48);
                        ui.add(
                            egui::Label::new(RichText::new(channel).font(t::semibold(12.0)))
                                .truncate(),
                        );
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(crate::chat::time_label(msg.created_at, true))
                                .font(t::font(11.5))
                                .color(p.text_muted),
                        )
                        .truncate(),
                    );
                });
                go
            })
            .inner
        })
        .inner;
    let (click, text_clicked) = ui_content
        .horizontal_top(|ui| {
            let author = cx.people.resolve(crate::people::from_author(&msg.author));
            let (rect, _) = ui.allocate_exact_size(vec2(30.0, 30.0), egui::Sense::hover());
            cx.people
                .paint(ui.painter(), rect.center(), 15.0, &author, 0.0, false);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = kit::GAP / 3.0;
                let (role, in_server) = match cx.scope {
                    Scope::Server(id) => (cx.model.name_color(id, author.id), true),
                    Scope::Dm(_) => (None, false),
                };
                let color =
                    crate::chat::nick_color(role, in_server, || t::avatar_color(&author.name));
                ui.add(
                    egui::Label::new(
                        RichText::new(author.shown_name())
                            .font(t::semibold(13.5))
                            .color(color),
                    )
                    .truncate(),
                );
                let click = if msg.content.is_empty() {
                    (None, false)
                } else {
                    markup_ui::message_with_click(
                        ui,
                        msg.id,
                        &msg.content,
                        t::font(13.5),
                        p.text,
                        &cx.chat.spoilers,
                        &message_marks(&msg.content, terms),
                        false,
                        None,
                    )
                };
                if let Some(img) = msg.attachments.iter().find(|a| a.is_image()) {
                    cx.chat.search_preview(ui, img);
                }
                click
            })
            .inner
        })
        .inner;
    let response = frame
        .allocate_space(ui)
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if response.contains_pointer() && !selected {
        frame.frame.stroke.color = p.border_strong;
    }
    frame.paint(ui);
    (go || text_clicked, click)
}

fn should_jump(card_clicked: bool, click: Option<&markup_ui::Click>) -> bool {
    card_clicked && click.is_none()
}

fn message_marks(src: &str, terms: &[String]) -> Vec<Range<usize>> {
    let visible = markup::visible(src, &markup::parse(src));
    highlight(&visible, terms)
}

fn pagination(ui: &mut Ui, page: u32, pages: u32) -> Option<u32> {
    let last = pages.saturating_sub(1);
    let start = page.saturating_sub(2).min(pages.saturating_sub(5));
    let end = (start + 5).min(pages.max(1));
    // В резерве пять номеров, чтобы кнопки не прыгали при перелистывании.
    let width = 26.0 * (end - start + 2) as f32 + kit::GAP / 2.0 * (end - start + 1) as f32;
    ui.spacing_mut().interact_size.y = 26.0;
    ui.horizontal(|ui| {
        ui.add_space(((ui.available_width() - width) / 2.0 - ui.spacing().item_spacing.x).max(0.0));
        ui.spacing_mut().item_spacing.x = kit::GAP / 2.0;
        let p = t::p();
        let button = |ui: &mut Ui, label: &str, active: bool, enabled: bool| {
            let (fill, color) = if active {
                (p.accent_strong, p.on_accent)
            } else {
                (p.surface_2, p.text_muted)
            };
            ui.add_enabled(
                enabled,
                egui::Button::new(RichText::new(label).font(t::font(13.0)).color(color))
                    .fill(fill)
                    .stroke(egui::Stroke::NONE)
                    .min_size(vec2(26.0, 26.0))
                    .corner_radius(kit::R_ROW),
            )
            .clicked()
        };
        let mut next = None;
        if button(ui, "‹", false, page > 0) {
            next = Some(page.saturating_sub(1).min(last));
        }
        for n in start..end {
            if button(ui, &(n + 1).to_string(), n == page, true) && n != page {
                next = Some(n);
            }
        }
        if button(ui, "›", false, page < last) {
            next = Some(page + 1);
        }
        next
    })
    .inner
}

/// Диапазоны исходных символов. Карта индексов учитывает строчные формы из нескольких символов.
pub fn highlight(text: &str, terms: &[String]) -> Vec<Range<usize>> {
    let mut lower = Vec::new();
    let mut positions = Vec::new();
    for (index, ch) in text.chars().enumerate() {
        for ch in ch.to_lowercase() {
            lower.push(ch);
            positions.push(index);
        }
    }
    let mut ranges = Vec::new();
    for term in terms {
        let term: Vec<_> = term.chars().flat_map(char::to_lowercase).collect();
        if term.is_empty() {
            continue;
        }
        for (start, candidate) in lower.windows(term.len()).enumerate() {
            if candidate == term {
                ranges.push(positions[start]..positions[start + term.len() - 1] + 1);
            }
        }
    }
    ranges.sort_unstable_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(last) = merged.last_mut()
            && range.start < last.end
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        time::Duration,
    };

    use super::*;

    #[test]
    fn prefix_reads_only_the_last_token() {
        let mut search = Search::default();
        for (text, expected) in [
            ("стрим от:Пе", Some((FilterKind::From, "Пе"))),
            ("стрим\tв:", Some((FilterKind::In, ""))),
            ("есть:кар", Some((FilterKind::Has, "кар"))),
            ("стрим от:Пе ", None),
            ("неот:Пе", None),
            ("https://example.org", None),
        ] {
            search.text = text.into();
            assert_eq!(search.prefix(), expected, "{text}");
        }
    }

    #[test]
    fn chips_build_params_and_reset_pagination_on_change() {
        let mut search = Search {
            text: "стрим от:Пе".into(),
            page: 2,
            ..Default::default()
        };
        search.add_chip(Chip::From(1, "Петя".into()));
        assert_eq!(search.text, "стрим ");
        assert_eq!(search.page, 0);
        assert_eq!(search.pop_chip(), None);

        search.add_chip(Chip::From(2, "Оля".into()));
        search.add_chip(Chip::In(3, "Общий".into()));
        search.add_chip(Chip::Has(Has::Image));
        search.add_chip(Chip::Has(Has::File));
        search.add_chip(Chip::Has(Has::Link));
        search.page = 3;
        search.add_chip(Chip::Has(Has::Link));
        assert_eq!(search.chips().len(), 5);
        assert_eq!(search.page, 3);

        search.set_order(Order::Old);
        assert_eq!(search.page, 0);
        search.page = 2;
        assert_eq!(
            search.params(),
            SearchParams {
                q: "стрим".into(),
                author: Some(2),
                channel: Some(3),
                has: vec![Has::Image, Has::File, Has::Link],
                order: Order::Old,
                offset: 2 * limits::SEARCH_PAGE,
            }
        );
        search.text.clear();
        assert_eq!(search.pop_chip(), Some(Chip::Has(Has::Link)));
        assert_eq!(search.page, 0);
        assert_eq!(search.remove_chip(0), Some(Chip::From(2, "Оля".into())));
        assert_eq!(search.params().author, None);
    }

    #[test]
    fn highlight_uses_character_offsets_and_merges_overlaps() {
        assert_eq!(
            highlight("🙂 Стрима и СТРИМЫ", &["стрим".into(), "рим".into()]),
            vec![2..7, 11..16],
        );
        assert_eq!(
            highlight("İСтрим", &["стрим".into(), String::new()]),
            vec![1..6]
        );
        assert!(highlight("мимо", &["стрим".into()]).is_empty());
    }

    #[test]
    fn message_marks_use_visible_character_offsets() {
        assert_eq!(
            message_marks("**Стрима** ||стрим||", &["стрим".into()]),
            vec![0..5, 7..12],
        );
    }

    #[test]
    fn only_ordinary_card_clicks_jump_to_the_message() {
        assert!(!should_jump(true, Some(&markup_ui::Click::Spoiler(0))));
        assert!(!should_jump(
            true,
            Some(&markup_ui::Click::Link("https://example.com".into())),
        ));
        assert!(should_jump(true, None));
        assert!(!should_jump(false, None));
    }

    #[test]
    fn result_card_gives_the_spoiler_priority_over_the_card_click() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ctx = egui::Context::default();
        t::install_for_test(&ctx);
        let api = Api::new("http://127.0.0.1:1", None);
        let people = People::new(rt.handle().clone(), ctx.clone(), api.clone());
        let mut chat = Chat::new(rt.handle().clone(), ctx.clone(), api);
        let model = Model::default();
        let msg = serde_json::from_value(serde_json::json!({
            "id": 8, "channel_id": 3, "author": {"id": 2, "name": "Петя"},
            "content": "**Текст** ||секрет||", "created_at": 1,
        }))
        .unwrap();
        let mut render = |events| {
            let mut jump = false;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(380.0, 180.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    jump = result_card(
                        ui,
                        &msg,
                        "Канал",
                        &[],
                        false,
                        &mut CardContext {
                            scope: Scope::Dm(3),
                            model: &model,
                            people: &people,
                            chat: &mut chat,
                        },
                    );
                },
            );
            output.textures_delta.clear();
            (output, jump, chat.spoilers.is_open(8, 0))
        };
        let (output, _, _) = render(vec![]);
        let text = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == "Текст секрет" => {
                    Some(text)
                }
                _ => None,
            })
            .unwrap();
        let row = &text.galley.rows[0];
        let pos_at = |index: usize| {
            let glyph = &row.glyphs[index];
            text.pos
                + row.pos.to_vec2()
                + vec2(glyph.pos.x + glyph.advance_width / 2.0, row.height() / 2.0)
        };
        let mut click_at = |pos| {
            let button = |pressed| egui::Event::PointerButton {
                pos,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: egui::Modifiers::NONE,
            };
            render(vec![egui::Event::PointerMoved(pos), button(true)]);
            let (_, jump, open) = render(vec![button(false)]);
            (jump, open)
        };
        assert_eq!(click_at(pos_at(7)), (false, true));
        assert_eq!(click_at(pos_at(0)), (true, true));
        // Фон карточки вне текста — тоже переход.
        assert_eq!(click_at(pos_at(11) + vec2(80.0, 0.0)), (true, true));
    }

    #[test]
    fn edits_and_deletes_match_the_card_by_channel_and_id() {
        let msg = serde_json::from_value(serde_json::json!({
            "id": 8, "channel_id": 3, "author": {"id": 5, "name": "Петя"},
            "content": "стрим", "created_at": 1,
        }))
        .unwrap();
        let mut search = Search {
            status: Status::Done(SearchResults {
                total: 26,
                terms: vec!["стрим".into()],
                messages: vec![msg],
            }),
            ..Default::default()
        };
        search.on_edited(4, 8, "другой канал");
        search.on_deleted(3, 10);
        search.on_deleted(4, 8);
        let Status::Done(results) = &search.status else {
            panic!("ожидались результаты")
        };
        assert_eq!(results.messages[0].content, "стрим");
        assert_eq!(results.total, 26);

        search.selected = Some(8);
        search.on_edited(3, 8, "стрим завтра");
        let Status::Done(results) = &search.status else {
            panic!("ожидались результаты")
        };
        assert_eq!(results.messages[0].content, "стрим завтра");
        search.on_deleted(3, 8);
        search.on_deleted(3, 8);
        assert_eq!(search.selected, None);
        assert_eq!(
            search.status,
            Status::Done(SearchResults {
                total: 25,
                terms: vec!["стрим".into()],
                messages: vec![]
            })
        );
    }

    fn card(id: i64, channel: i64) -> proto::Message {
        serde_json::from_value(serde_json::json!({
            "id": id, "channel_id": channel, "author": {"id": 5, "name": "Петя"},
            "content": "стрим", "created_at": 1,
        }))
        .unwrap()
    }

    #[test]
    fn emptied_page_is_refetched_with_the_submitted_query() {
        // 26 совпадений, открыта вторая страница с одной карточкой
        let mut search = Search {
            page: 1,
            submitted: Some(SearchParams {
                q: "стрим".into(),
                offset: 25,
                ..Default::default()
            }),
            status: Status::Done(SearchResults {
                total: 26,
                terms: vec![],
                messages: vec![card(8, 3)],
            }),
            ..Default::default()
        };
        search.on_deleted(3, 8);
        assert_eq!(search.stale_page(), Some(0));
        assert_eq!(
            search.stale_page(),
            None,
            "одно перечитывание на одно опустение"
        );
        let params = search.repeat_params(SearchAct::Page(0)).unwrap();
        assert_eq!(
            (params.q.as_str(), params.offset, search.page),
            ("стрим", 0, 0)
        );

        // последнее совпадение на первой странице — перечитывать нечего
        let mut search = Search {
            status: Status::Done(SearchResults {
                total: 1,
                terms: vec![],
                messages: vec![card(8, 3)],
            }),
            ..Default::default()
        };
        search.on_deleted(3, 8);
        assert_eq!(search.stale_page(), None);
    }

    #[test]
    fn lost_channel_drops_only_its_cards() {
        let mut search = Search {
            status: Status::Done(SearchResults {
                total: 3,
                terms: vec![],
                messages: vec![card(1, 3), card(2, 4), card(3, 3)],
            }),
            ..Default::default()
        };
        search.forget_channel(3);
        let Status::Done(results) = &search.status else {
            panic!("ожидались результаты")
        };
        assert_eq!(results.total, 1);
        assert_eq!(
            results.messages.iter().map(|m| m.id).collect::<Vec<_>>(),
            [2]
        );
        assert_eq!(search.stale_page(), None);
        search.forget_channel(4);
        assert_eq!(
            search.stale_page(),
            None,
            "total 0 на первой странице — пусто, без запроса"
        );
    }

    #[test]
    fn reset_discards_the_in_flight_response() {
        let (tx, rx) = mpsc::channel();
        let mut search = Search {
            open: true,
            text: "стрим".into(),
            page: 2,
            status: Status::Loading,
            selected: Some(8),
            pending: Some(rx),
            ..Default::default()
        };
        tx.send(Ok(SearchResults::default())).unwrap();
        search.reset();
        search.on_result();
        assert!(!search.open);
        assert_eq!(search.params(), SearchParams::default());
        assert_eq!(search.selected, None);
        assert_eq!(search.status, Status::Idle);
    }

    fn serve_once(status: &str, body: &str) -> (Api, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = Api::new(&format!("http://{}", listener.local_addr().unwrap()), None);
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        );
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&socket);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            socket.write_all(response.as_bytes()).unwrap();
            request_line
        });
        (api, server)
    }

    #[test]
    fn sends_server_and_dm_queries_and_handles_any_404() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ctx = egui::Context::default();
        let mut search = Search {
            text: "Стрим & +".into(),
            ..Default::default()
        };
        search.add_chip(Chip::From(5, "Петя".into()));
        search.add_chip(Chip::In(3, "Общий".into()));
        search.add_chip(Chip::Has(Has::Image));
        search.add_chip(Chip::Has(Has::File));
        search.add_chip(Chip::Has(Has::Link));
        search.set_order(Order::Old);
        search.page = 1;
        for (scope, status, body, path, channel, expected) in [
            (
                Scope::Server(2),
                "200 OK",
                r#"{"total":26,"terms":["стрим"],"messages":[]}"#,
                "/servers/2/search",
                "&channel=3",
                Status::Done(SearchResults {
                    total: 26,
                    terms: vec!["стрим".into()],
                    messages: vec![],
                }),
            ),
            (
                Scope::Server(2),
                "404 Not Found",
                "",
                "/servers/2/search",
                "&channel=3",
                Status::Unsupported,
            ),
            (
                Scope::Dm(4),
                "404 Not Found",
                r#"{"error":"not_found","message":"not found"}"#,
                "/dms/4/search",
                "",
                Status::Unsupported,
            ),
            (
                Scope::Dm(4),
                "500 Internal Server Error",
                r#"{"error":"not_found","message":"not found"}"#,
                "/dms/4/search",
                "",
                Status::Failed("Не найдено.".into()),
            ),
        ] {
            let (api, server) = serve_once(status, body);
            search.submit(&api, rt.handle(), &ctx, scope);
            assert_eq!(search.status, Status::Loading);
            rt.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while search.status == Status::Loading {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                        search.on_result();
                    }
                })
                .await
                .unwrap();
            });
            assert_eq!(search.status, expected);
            let line = server.join().unwrap();
            assert_eq!(
                line,
                format!(
                    "GET {path}?q=%D0%A1%D1%82%D1%80%D0%B8%D0%BC%20%26%20%2B&order=old&offset=25&author=5{channel}&has=image%2Cfile%2Clink HTTP/1.1\r\n"
                )
            );
        }
    }

    #[test]
    fn paging_sort_and_retry_keep_the_submitted_query() {
        let mut search = Search {
            text: "черновик".into(),
            submitted: Some(SearchParams {
                q: "стрим".into(),
                author: Some(3),
                ..Default::default()
            }),
            ..Default::default()
        };
        let page = search.repeat_params(SearchAct::Page(2)).unwrap();
        assert_eq!(page.offset, 2 * limits::SEARCH_PAGE);
        assert_eq!(page.q, "стрим");
        assert_eq!(page.author, Some(3));
        assert_eq!(search.repeat_params(SearchAct::Retry), Some(page.clone()));

        assert_eq!(
            search.repeat_params(SearchAct::Sort(Order::Old)),
            Some(SearchParams {
                offset: 0,
                order: Order::Old,
                ..page
            }),
        );
        assert_eq!(search.text, "черновик");
    }

    #[test]
    fn channel_filter_is_absent_in_dm() {
        let mut search = Search::default();
        let (_, menu) = suggestions(&search, Scope::Dm(1), &[], &[]);
        assert_eq!(menu.len(), 2);
        assert!(
            menu.iter()
                .all(|item| !matches!(item, Suggestion::Filter(FilterKind::In, _)))
        );
        search.text = "в:".into();
        assert!(suggestions(&search, Scope::Dm(1), &[], &[]).1.is_empty());
    }

    #[test]
    fn delete_while_loading_is_applied_to_the_response() {
        let (tx, rx) = mpsc::channel();
        let mut search = Search {
            pending: Some(rx),
            ..Default::default()
        };
        let msg = serde_json::from_value(serde_json::json!({
            "id": 8, "channel_id": 3, "author": {"id": 5, "name": "Петя"},
            "content": "стрим", "created_at": 1,
        }))
        .unwrap();
        search.on_deleted(3, 8);
        tx.send(Ok(SearchResults {
            total: 1,
            messages: vec![msg],
            terms: vec![],
        }))
        .unwrap();
        search.on_result();
        assert_eq!(search.status, Status::Done(SearchResults::default()));
    }
}

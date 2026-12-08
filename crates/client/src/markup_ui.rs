//! Форматирование текста сообщений и полей ввода.

use std::{collections::HashSet, ops::Range, sync::Arc};

use eframe::egui::{
    Align, Align2, Color32, CursorIcon, FontId, Galley, Id, Label, Painter, Pos2, Rect, Sense,
    Stroke, StrokeKind, Ui, pos2,
    text::{LayoutJob, TextFormat},
    text_selection::LabelSelectionState,
    vec2,
};

use crate::{
    emoji::{
        paint,
        text::{Seg, segments},
    },
    markup::{self, Run, Style},
    theme as t,
};

#[derive(Default)]
pub struct Spoilers(HashSet<(i64, u16)>);

impl Spoilers {
    pub fn is_open(&self, msg: i64, i: u16) -> bool {
        self.0.contains(&(msg, i))
    }

    pub fn toggle(&mut self, msg: i64, i: u16) {
        if !self.0.remove(&(msg, i)) {
            self.0.insert((msg, i));
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Click {
    Spoiler(u16),
    Link(String),
}

#[derive(Clone, Copy)]
enum Decoration {
    Code,
    Block,
    Quote,
}

struct Emoji<'a> {
    chars: Range<usize>,
    text: &'a str,
    size: f32,
    padding: f32,
}

#[derive(Default)]
struct MessageLayout<'a> {
    job: LayoutJob,
    decorations: Vec<(Range<usize>, Decoration)>,
    spoilers: Vec<(Range<usize>, u16)>,
    links: Vec<(Range<usize>, &'a str)>,
    emojis: Vec<Emoji<'a>>,
    edited: Range<usize>,
}

fn message_selection_galley(mut galley: Arc<Galley>, mut remaining: usize) -> Arc<Galley> {
    // Сохраняем меш и переносы пометки, но убираем её из текста и позиций курсора.
    let selection = Arc::make_mut(&mut galley);
    let job = Arc::make_mut(&mut selection.job);
    let mark = job.sections.pop().unwrap();
    job.text.truncate(mark.byte_range.start.0);
    for row in &mut selection.rows {
        if remaining < row.glyphs.len() {
            let row = Arc::make_mut(&mut row.row);
            row.visuals.glyph_vertex_range.end = row.glyphs[remaining].first_vertex as usize;
            row.size.x = row.glyphs[..remaining]
                .last()
                .map_or(0.0, |glyph| glyph.max_x());
            row.glyphs.truncate(remaining);
        }
        remaining = remaining.saturating_sub(row.char_count_including_newline().0);
    }
    galley
}

fn text_format(style: Style, font: &FontId, color: Color32, hidden: bool) -> TextFormat {
    let font_id = if style.code || style.block {
        FontId::monospace(font.size)
    } else if style.bold {
        t::bold(font.size)
    } else {
        font.clone()
    };
    let color = if hidden {
        Color32::TRANSPARENT
    } else if style.link {
        t::p().accent_text
    } else {
        color
    };
    TextFormat {
        font_id,
        color,
        italics: style.italic,
        underline: if style.underline && !hidden {
            Stroke::new(1.0, color)
        } else {
            Stroke::NONE
        },
        strikethrough: if style.strike && !hidden {
            Stroke::new(1.0, color)
        } else {
            Stroke::NONE
        },
        valign: Align::Center,
        ..Default::default()
    }
}

/// Форматирование для TextEdit с сохранением всех символов исходника.
pub fn edit_job(
    text: &str,
    font: FontId,
    color: Color32,
    wrap: f32,
    mut measure: impl FnMut(&str, &FontId) -> f32,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap;
    for run in markup::parse(text) {
        let text = &text[run.src];
        if run.marker {
            let format = text_format(Style::default(), &font, t::p().text_faint, false);
            job.append(text, 0.0, format);
            continue;
        }
        let style = run.style;
        let mut format = text_format(style, &font, color, false);
        if style.spoiler.is_some() {
            format.background = t::p().surface_2;
        } else if style.code || style.block {
            format.background = t::p().surface;
        }
        for seg in segments(text) {
            match seg {
                Seg::Text(text) => job.append(text, 0.0, format.clone()),
                Seg::Emoji(emoji) => {
                    let mut placeholder = format.clone();
                    placeholder.color = Color32::TRANSPARENT;
                    // Увеличенный шрифт заполнителя не должен растягивать строку поля.
                    placeholder.line_height = Some(format.font_id.size * 1.3);
                    let pad =
                        reserve_emoji(emoji, &mut placeholder, paint::EDIT_EMOJI_W, &mut measure);
                    job.append(emoji, pad, placeholder);
                }
            }
        }
    }
    job
}

fn reserve_emoji(
    emoji: &str,
    format: &mut TextFormat,
    target: f32,
    measure: &mut impl FnMut(&str, &FontId) -> f32,
) -> f32 {
    let mut width = measure(emoji, &format.font_id);
    // При мягком переносе egui убирает leading_space у первого глифа строки.
    if width > 0.0 && width < target {
        format.font_id.size *= target / width;
        width = measure(emoji, &format.font_id);
    }
    (target - width).max(0.0)
}

fn layout<'a>(
    msg: i64,
    src: &'a str,
    font: &FontId,
    color: Color32,
    spoilers: &Spoilers,
    edited: bool,
    measure: impl FnMut(&str, &FontId) -> f32,
) -> MessageLayout<'a> {
    let runs = markup::parse(src);
    let jumbo = paint::jumbo(&markup::visible(src, &runs));
    let emoji_size = (font.size * if jumbo { 2.2 } else { 1.25 }).round();
    let mut out = layout_runs(
        src,
        runs,
        font,
        color,
        emoji_size,
        |id| spoilers.is_open(msg, id),
        measure,
    );
    if edited {
        let chars = out.job.text.chars().count();
        let mark = " (изменено)";
        out.job.append(
            mark,
            0.0,
            TextFormat {
                valign: Align::Center,
                ..TextFormat::simple(t::font(11.0), t::p().text_faint)
            },
        );
        out.edited = chars..chars + mark.chars().count();
    }
    out
}

fn layout_runs<'a>(
    src: &'a str,
    runs: Vec<Run>,
    font: &FontId,
    color: Color32,
    emoji_size: f32,
    is_open: impl Fn(u16) -> bool,
    mut measure: impl FnMut(&str, &FontId) -> f32,
) -> MessageLayout<'a> {
    let mut out = MessageLayout::default();
    let mut chars = 0;
    for run in runs.into_iter().filter(|run| !run.marker) {
        let text = &src[run.src];
        let style = run.style;
        let end = chars + text.chars().count();
        let range = chars..end;
        let hidden = style.spoiler.is_some_and(|id| !is_open(id));
        if let Some(id) = style.spoiler {
            match out.spoilers.last_mut() {
                Some((last, prev)) if *prev == id && last.end == chars => last.end = end,
                _ => out.spoilers.push((range.clone(), id)),
            }
        }
        if style.link {
            out.links.push((range.clone(), text));
        }
        if style.quote {
            out.decorations.push((range.clone(), Decoration::Quote));
        }
        let format = text_format(style, font, color, hidden);
        if style.code || style.block {
            let kind = if style.block {
                Decoration::Block
            } else {
                Decoration::Code
            };
            out.decorations.push((range, kind));
            out.job.append(text, 0.0, format);
            chars = end;
            continue;
        }
        for seg in segments(text) {
            match seg {
                Seg::Text(text) => {
                    out.job.append(text, 0.0, format.clone());
                    chars += text.chars().count();
                }
                Seg::Emoji(text) => {
                    let mut emoji_format = format.clone();
                    let target = emoji_size + 2.0;
                    let padding = reserve_emoji(text, &mut emoji_format, target, &mut measure);
                    emoji_format.color = Color32::TRANSPARENT;
                    emoji_format.line_height = Some(target.max(font.size * 1.3));
                    emoji_format.underline = Stroke::NONE;
                    emoji_format.strikethrough = Stroke::NONE;
                    let end = chars + text.chars().count();
                    if !hidden {
                        out.emojis.push(Emoji {
                            chars: chars..end,
                            text,
                            size: emoji_size,
                            padding,
                        });
                    }
                    out.job.append(text, padding, emoji_format);
                    chars = end;
                }
            }
        }
    }
    out
}

/// `proto::quote_text` склеивает строки пробелом, и строчный код может «съесть» `||`,
/// который в исходнике открывал спойлер (код не переходит через перенос). Пары `||`
/// после этого уже не восстановить, поэтому всё от первого `||` внутри кода до конца
/// цитаты прячем: лишняя маска лучше раскрытого спойлера.
fn hide_spoilers_in_code(src: &str, runs: Vec<markup::Run>) -> Vec<markup::Run> {
    let Some(cut) = runs.iter().find_map(|run| {
        let code = !run.marker && (run.style.code || run.style.block);
        code.then(|| src[run.src.clone()].find("||").map(|i| run.src.start + i))
            .flatten()
    }) else {
        return runs;
    };
    let id = runs
        .iter()
        .filter_map(|run| run.style.spoiler)
        .max()
        .map_or(0, |id| id + 1);
    let mut out = Vec::with_capacity(runs.len() + 1);
    for mut run in runs {
        if run.src.end <= cut {
            out.push(run);
            continue;
        }
        if run.src.start < cut {
            let mut head = run.clone();
            head.src.end = cut;
            out.push(head);
            run.src.start = cut;
        }
        run.style.spoiler = Some(id);
        out.push(run);
    }
    out
}

fn line_layout<'a>(
    src: &'a str,
    font: &FontId,
    color: Color32,
    max_w: f32,
    measure: impl FnMut(&str, &FontId) -> f32,
) -> MessageLayout<'a> {
    let mut out = layout_runs(
        src,
        hide_spoilers_in_code(src, markup::parse_truncated(src)),
        font,
        color,
        (font.size * 1.25).round(),
        |_| false,
        measure,
    );
    // Заменяем переносы после разбора, сохраняя байтовые границы секций.
    if out.job.text.contains(['\r', '\n']) {
        out.job.text = out.job.text.replace(['\r', '\n'], " ");
    }
    out.job.break_on_newline = false;
    out.job.wrap = eframe::egui::text::TextWrapping::truncate_at_width(max_w);
    out
}

struct Rows<'a> {
    galley: &'a Galley,
    pos: Pos2,
    /// Начальные индексы строк в символах, включая явные переносы.
    starts: Vec<usize>,
}

impl<'a> Rows<'a> {
    fn new(galley: &'a Galley, pos: Pos2) -> Self {
        let mut starts = Vec::with_capacity(galley.rows.len() + 1);
        starts.push(0);
        for row in &galley.rows {
            starts.push(starts.last().unwrap() + row.char_count_including_newline().0);
        }
        Self {
            galley,
            pos,
            starts,
        }
    }

    fn rects(&self, range: &Range<usize>, padding: f32) -> impl Iterator<Item = Rect> + '_ {
        let start = range.start;
        let end = range.end;
        let first = self.starts[1..].partition_point(|&next| next <= start);
        let last = self.starts[..self.galley.rows.len()].partition_point(|&next| next < end);
        (first..if start < end { last } else { first }).map(move |i| {
            let row = &self.galley.rows[i];
            let start = start.saturating_sub(self.starts[i]);
            let end = end - self.starts[i];
            let glyphs = &row.glyphs;
            let x = glyphs.get(start).map_or(row.size.x, |g| g.pos.x);
            let before = start
                .checked_sub(1)
                .and_then(|i| glyphs.get(i))
                .map_or(-row.pos.x, |g| g.max_x());
            let left = x - padding.min((x - before).max(0.0));
            let right = if end > glyphs.len() && row.ends_with_newline {
                // egui выделяет явный перенос прямоугольником в половину высоты строки.
                row.size.x + (row.size.y / 2.0).max(4.0)
            } else if end > glyphs.len() {
                row.size.x + 4.0
            } else {
                glyphs[end - 1].max_x().max(left)
            };
            Rect::from_min_max(pos2(left, 0.0), pos2(right, row.size.y))
                .translate(row.pos.to_vec2() + self.pos.to_vec2())
        })
    }
}

fn spoiler_mask(painter: &Painter, rect: Rect) {
    let p = t::p();
    painter.rect_filled(rect, 3.0, p.surface_2);
    let clipped = painter.with_clip_rect(rect.shrink(1.0));
    let mut x = rect.left() - rect.height();
    while x < rect.right() {
        clipped.line_segment(
            [pos2(x, rect.bottom()), pos2(x + rect.height(), rect.top())],
            Stroke::new(2.0, p.row_active),
        );
        x += 5.0;
    }
    painter.rect_stroke(rect, 3.0, Stroke::new(1.0, p.border), StrokeKind::Inside);
}

fn code_box(painter: &Painter, rect: Rect) {
    let p = t::p();
    painter.rect(
        rect.expand2(vec2(2.0, 0.0)),
        5.0,
        p.surface,
        Stroke::new(1.0, p.border),
        StrokeKind::Inside,
    );
}

fn paint_emoji(painter: &Painter, span: Rect, emoji: &Emoji<'_>, font: &FontId, color: Color32) {
    let size = emoji.size.min(span.width());
    let rect = Rect::from_center_size(span.center(), vec2(size, size));
    if !paint::paint(painter, rect, emoji.text) {
        painter.text(
            span.center(),
            Align2::CENTER_CENTER,
            emoji.text,
            font.clone(),
            color,
        );
    }
}

/// Рисует одну строку цитаты от левого края `at` и возвращает её ширину.
pub fn line(
    painter: &Painter,
    at: Pos2,
    src: &str,
    font: FontId,
    color: Color32,
    max_w: f32,
) -> f32 {
    if max_w <= 0.0 {
        return 0.0;
    }
    let layout = line_layout(src, &font, color, max_w, |text, font| {
        painter
            .layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE)
            .size()
            .x
    });
    let galley = painter.layout_job(layout.job);
    let size = galley.size();
    let pos = pos2(at.x, at.y - size.y / 2.0);
    let width = size.x.min(max_w);
    let painter = painter.with_clip_rect(Rect::from_min_size(pos, vec2(width, size.y)));
    let rows = Rows::new(&galley, pos);
    for (range, kind) in &layout.decorations {
        if matches!(kind, Decoration::Code | Decoration::Block) {
            for rect in rows.rects(range, 0.0) {
                code_box(&painter, rect);
            }
        }
    }
    painter.galley(pos, galley.clone(), color);
    // Последний глиф сокращённой галеи — многоточие, поверх него эмодзи не рисуем.
    let visible_chars = rows
        .starts
        .last()
        .unwrap()
        .saturating_sub(usize::from(galley.elided));
    for emoji in &layout.emojis {
        if emoji.chars.end <= visible_chars {
            for span in rows.rects(&emoji.chars, emoji.padding) {
                paint_emoji(&painter, span, emoji, &font, color);
            }
        }
    }
    for (range, _) in &layout.spoilers {
        for rect in rows.rects(range, 0.0) {
            spoiler_mask(&painter, rect);
        }
    }
    width
}

#[allow(clippy::too_many_arguments)] // Общий интерфейс ленты, outbox и поиска.
pub fn message(
    ui: &mut Ui,
    msg: i64,
    src: &str,
    font: FontId,
    color: Color32,
    spoilers: &Spoilers,
    marks: &[Range<usize>],
    selectable: bool,
    edited: Option<i64>,
) -> Option<Click> {
    message_with_click(
        ui, msg, src, font, color, spoilers, marks, selectable, edited,
    )
    .0
}

#[allow(clippy::too_many_arguments)] // Те же параметры отрисовки, что у message.
pub fn message_with_click(
    ui: &mut Ui,
    msg: i64,
    src: &str,
    font: FontId,
    color: Color32,
    spoilers: &Spoilers,
    marks: &[Range<usize>],
    selectable: bool,
    edited: Option<i64>,
) -> (Option<Click>, bool) {
    let layout = layout(
        msg,
        src,
        &font,
        color,
        spoilers,
        edited.is_some(),
        |text, font| {
            ui.painter()
                .layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE)
                .size()
                .x
        },
    );
    let interactive = !layout.spoilers.is_empty() || !layout.links.is_empty();
    let label = Label::new(layout.job).wrap().selectable(selectable);
    let label = if interactive {
        label.sense(Sense::click())
    } else {
        label
    };
    let (pos, galley, response) = label.layout_in_ui(ui);
    if !ui.is_rect_visible(response.rect) {
        return (None, false);
    }

    let rows = Rows::new(&galley, pos);
    let pointer = response
        .interact_pointer_pos()
        .filter(|_| response.clicked())
        .or_else(|| response.hover_pos());
    let painter = ui.painter();
    let p = t::p();
    let mut quote_rect = Rect::NOTHING;
    for (range, kind) in &layout.decorations {
        let rects = rows.rects(range, 0.0);
        if matches!(kind, Decoration::Quote) {
            for rect in rects {
                let bar = Rect::from_min_max(
                    pos2(pos.x - 7.0, rect.top()),
                    pos2(pos.x - 3.0, rect.bottom()),
                );
                if quote_rect.is_positive() && bar.top() > quote_rect.bottom() {
                    painter.rect_filled(quote_rect, 2.0, p.border_strong);
                    quote_rect = Rect::NOTHING;
                }
                quote_rect = quote_rect.union(bar);
            }
            continue;
        }
        if matches!(kind, Decoration::Block) {
            let rect = rects.fold(Rect::NOTHING, Rect::union);
            if rect.is_positive() {
                code_box(painter, rect);
            }
        } else {
            rects.for_each(|rect| code_box(painter, rect));
        }
    }
    if quote_rect.is_positive() {
        painter.rect_filled(quote_rect, 2.0, p.border_strong);
    }

    let spoiler_rects: Vec<_> = layout
        .spoilers
        .iter()
        .flat_map(|(range, id)| {
            let open = spoilers.is_open(msg, *id);
            rows.rects(range, 0.0)
                .map(move |rect| (*id, open, rect.expand2(vec2(1.0, 0.0))))
        })
        .collect();
    for &(_, open, rect) in &spoiler_rects {
        if open {
            painter.rect_filled(rect, 3.0, p.surface_2);
        }
    }
    for range in marks {
        for rect in rows.rects(range, 0.0) {
            painter.rect_filled(rect, 2.0, p.accent_soft);
        }
    }

    if selectable {
        let selection = if layout.edited.is_empty() {
            galley.clone()
        } else {
            message_selection_galley(galley.clone(), layout.edited.start)
        };
        LabelSelectionState::label_text_selection(
            ui,
            &response,
            pos,
            selection,
            color,
            Stroke::NONE,
        );
    } else {
        painter.galley(pos, galley.clone(), color);
    }

    for emoji in &layout.emojis {
        for span in rows.rects(&emoji.chars, emoji.padding) {
            paint_emoji(painter, span, emoji, &font, color);
            if pointer.is_some_and(|pos| span.contains(pos)) {
                let hint = paint::hint(emoji.text);
                if !hint.is_empty() {
                    response.clone().on_hover_text(hint);
                }
            }
        }
    }

    let mut hit = None;
    if let Some(pointer) = pointer {
        let spoiler = spoiler_rects
            .iter()
            .find(|(_, _, rect)| rect.contains(pointer));
        if let Some(&(id, false, _)) = spoiler {
            hit = Some(Click::Spoiler(id));
        } else {
            for (range, url) in &layout.links {
                if rows.rects(range, 0.0).any(|rect| rect.contains(pointer)) {
                    hit = Some(Click::Link((*url).to_owned()));
                    for rect in rows.rects(range, 0.0) {
                        let y = rect.bottom() - 1.0;
                        painter.line_segment(
                            [pos2(rect.left(), y), pos2(rect.right(), y)],
                            Stroke::new(1.0, p.accent_text),
                        );
                    }
                    break;
                }
            }
            if hit.is_none()
                && let Some(&(id, _, _)) = spoiler
            {
                hit = Some(Click::Spoiler(id));
            }
        }
    }
    for &(_, open, rect) in &spoiler_rects {
        if !open {
            spoiler_mask(painter, rect);
        }
    }

    if let Some(at) = edited {
        let rect = rows
            .rects(&layout.edited, 0.0)
            .fold(Rect::NOTHING, Rect::union);
        let mark = ui.interact(rect, Id::new(("edited", msg)), Sense::hover());
        if mark
            .hover_pos()
            .is_some_and(|pos| rows.rects(&layout.edited, 0.0).any(|r| r.contains(pos)))
        {
            mark.on_hover_text(crate::chat::edited_tooltip(at));
        }
    }
    if hit.is_some() {
        response.clone().on_hover_cursor(CursorIcon::PointingHand);
    }
    let clicked = response.clicked();
    (hit.filter(|_| clicked), clicked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_job_keeps_source_bytes_and_dims_every_marker() {
        let cases = [
            "",
            "**Ж😀** *к* _и_ __п__ ~~з~~ ||я👩‍💻||",
            "> `код 🔥` <https://example.com> \\*",
            "```rust\nlet fire = \"🔥\";\n```",
            "**нет | :fire: 😀\r\nследующая строка",
        ];
        let font = t::font(15.0);
        for src in cases {
            let job = edit_job(src, font.clone(), t::p().text, 85.0, |_, _| 16.0);
            assert_eq!(job.text.as_bytes(), src.as_bytes());
            assert_eq!(job.wrap.max_width, 85.0);
            for run in markup::parse(src) {
                for section in job.sections.iter().filter(|section| {
                    section.byte_range.start.0 < run.src.end
                        && section.byte_range.end.0 > run.src.start
                }) {
                    assert_eq!(
                        section.format.color == t::p().text_faint,
                        run.marker,
                        "{:?} in {src:?}",
                        &src[run.src.clone()]
                    );
                }
            }
        }
    }

    #[test]
    fn edit_job_styles_text_and_measures_emoji_with_its_section_font() {
        let font = t::font(15.0);
        let mono = FontId::monospace(font.size);
        let mut measured = Vec::new();
        let src = "**😀** *и* __п__ ~~з~~ `код🔥` ||спойлер|| <https://example.com>\n```\nблок\n```";
        let job = edit_job(src, font.clone(), t::p().text, 400.0, |emoji, font| {
            measured.push((emoji.to_owned(), font.clone()));
            paint::EDIT_EMOJI_W
        });
        let format = |fragment| {
            job.format_at_byte(eframe::egui::text::ByteIndex(src.find(fragment).unwrap()))
        };
        assert_eq!(
            measured,
            [("😀".into(), t::bold(font.size)), ("🔥".into(), mono.clone())]
        );
        assert_eq!(format("😀").color, Color32::TRANSPARENT);
        assert!(format("и").italics);
        assert_eq!(format("п").underline.color, t::p().text);
        assert_eq!(format("з").strikethrough.color, t::p().text);
        for fragment in ["код", "🔥", "блок"] {
            assert_eq!(format(fragment).font_id, mono);
            assert_eq!(format(fragment).background, t::p().surface);
        }
        assert_eq!(format("🔥").color, Color32::TRANSPARENT);
        assert_eq!(format("спойлер").background, t::p().surface_2);
        assert_eq!(format("спойлер").color, t::p().text);
        assert_eq!(format("https://").color, t::p().accent_text);
    }

    #[test]
    fn line_keeps_styles_and_flattens_parsed_newlines() {
        let font = t::font(13.0);
        let color = t::p().text_muted;
        let src = "**Ж** *к* __п__ ~~з~~\n```rust\nlet x\nlet y\n```";
        let layout = line_layout(src, &font, color, 160.0, |_, _| 16.0);
        assert_eq!(layout.job.text.trim_end(), "Ж к п з let x let y");
        let format = |word| {
            &layout
                .job
                .sections
                .iter()
                .find(|s| &layout.job.text[s.byte_range.start.0..s.byte_range.end.0] == word)
                .unwrap()
                .format
        };
        assert_eq!(format("Ж").font_id, t::bold(font.size));
        assert!(format("к").italics);
        assert_eq!(format("п").underline.color, color);
        assert_eq!(format("з").strikethrough.color, color);
        assert_eq!(format("let x let y").font_id, FontId::monospace(font.size));
    }

    #[test]
    fn line_masks_truncated_spoiler_and_omits_its_emoji_overlay() {
        let original = format!("**Да** 🔥 ||секрет 🔥 {}||", "я".repeat(220));
        let (_, quote) = proto::quote_text(&original);
        assert_eq!(quote.chars().count(), proto::limits::QUOTE_MAX + 1);
        let layout = line_layout(&quote, &t::font(13.0), t::p().text, 300.0, |_, _| 16.0);
        let tail = layout.job.text.find("секрет").unwrap();
        assert_eq!(&layout.job.text[..tail], "Да 🔥 ");
        assert_eq!(layout.spoilers, [(5..layout.job.text.chars().count(), 0)]);
        assert_eq!(layout.emojis.len(), 1);
        assert_eq!(layout.emojis[0].chars, 3..4);
        for section in layout
            .job
            .sections
            .iter()
            .filter(|s| s.byte_range.end.0 > tail)
        {
            assert_eq!(section.format.color, Color32::TRANSPARENT);
            assert_eq!(section.format.underline, Stroke::NONE);
            assert_eq!(section.format.strikethrough, Stroke::NONE);
        }
    }

    #[test]
    fn line_hides_tail_after_spoiler_eaten_by_code() {
        // Исходники: "`a\n||b` c||" и "||a|| `x\n||b` c|| d ||e||" после склейки строк.
        for (src, secret) in [("`a ||b` c||", " c"), ("||a|| `x ||b` c|| d ||e||", "e")] {
            let runs = hide_spoilers_in_code(src, markup::parse(src));
            let at = src.rfind(secret).unwrap();
            let run = runs.iter().find(|r| r.src.contains(&at)).unwrap();
            assert!(run.style.spoiler.is_some(), "{src}: {secret} виден");
            assert_eq!(runs.first().unwrap().src.start, 0);
            assert!(runs.windows(2).all(|w| w[0].src.end == w[1].src.start));
        }
        let src = "`a || b` и ||с||";
        let plain = markup::parse("**ж** `к` ||с||");
        assert_eq!(
            hide_spoilers_in_code("**ж** `к` ||с||", plain.clone()),
            plain
        );
        assert!(
            hide_spoilers_in_code(src, markup::parse(src))
                .last()
                .unwrap()
                .style
                .spoiler
                .is_some()
        );
    }

    #[test]
    fn line_masks_truncated_multiline_spoiler_after_quote_text() {
        let original = format!("`intro\n||demo` {}||", "x".repeat(220));
        let (_, quote) = proto::quote_text(&original);
        assert_eq!(quote.chars().count(), proto::limits::QUOTE_MAX + 1);

        let layout = line_layout(&quote, &t::font(13.0), t::p().text, 300.0, |_, _| 16.0);
        let text = &layout.job.text;
        let start = text.find("demo").expect("quote layout should contain demo");
        assert!(text.ends_with("x…"));
        let mut tail = text[..start].chars().count()..text.chars().count();
        let first_uncovered = tail.find(|index| {
            !layout
                .spoilers
                .iter()
                .any(|(range, _)| range.contains(index))
        });
        let first_opaque = layout.job.sections.iter().find_map(|section| {
            let bytes = section.byte_range.start.0..section.byte_range.end.0;
            (bytes.start < text.len() && bytes.end > start && section.format.color.a() != 0)
                .then_some(bytes)
        });
        assert_eq!(
            (first_uncovered, first_opaque),
            (None, None),
            "expected no uncovered character or opaque section in the spoiler tail"
        );
    }

    fn job(src: &str) -> MessageLayout<'_> {
        layout(
            1,
            src,
            &t::font(15.0),
            t::p().text,
            &Spoilers::default(),
            false,
            |_, _| 16.0,
        )
    }

    #[test]
    fn layout_contains_visible_text() {
        for src in [
            "**жирный** *курсив* __п__ ~~з~~ \n> 🏳️‍🌈 цитата",
            "||секрет **с🔥**|| и <https://a.ru>.",
            "`🔥`\n```rust\nlet x = 1;\n```",
            "\\*экранировано\\*\n\n",
        ] {
            assert_eq!(job(src).job.text, markup::visible(src, &markup::parse(src)));
        }
        assert!(job("`🔥`").emojis.is_empty());
        assert!(job("||🔥||").emojis.is_empty());
        assert!(job("**🔥**").emojis[0].size > job("x🔥").emojis[0].size);
    }

    #[test]
    fn ranges_count_visible_chars() {
        let layout = job("**я** 🏳️‍🌈 ||**ж**\nз|| <https://a.ru/я> ||🔥||");
        assert_eq!(layout.spoilers, [(7..10, 0), (26..27, 1)]);
        assert_eq!(layout.links, [(11..25, "https://a.ru/я")]);
    }

    #[test]
    fn spoiler_toggle_is_per_message_and_index() {
        let mut spoilers = Spoilers::default();
        assert!(!spoilers.is_open(1, 0));
        spoilers.toggle(1, 0);
        spoilers.toggle(1, 1);
        spoilers.toggle(2, 0);
        spoilers.toggle(1, 0);
        assert!(!spoilers.is_open(1, 0));
        assert!(spoilers.is_open(1, 1));
        assert!(spoilers.is_open(2, 0));
    }

    #[test]
    fn edit_job_emoji_keeps_row_height() {
        let ctx = eframe::egui::Context::default();
        t::install_for_test(&ctx);
        ctx.run_ui(Default::default(), |_| {}).textures_delta.clear();
        let font = t::font(15.0);
        let height = |src: &str| {
            ctx.fonts_mut(|f| {
                let job = edit_job(src, font.clone(), t::p().text, 400.0, |s, font| {
                    f.layout_no_wrap(s.to_string(), font.clone(), Color32::WHITE).size().x
                });
                let galley = f.layout_job(job);
                assert_eq!(galley.rows.len(), 1, "{src:?}");
                galley.rows[0].height()
            })
        };
        let plain = height("short text");
        for src in ["short 😀 text", "`code🔥`", "**жирный 😀**"] {
            assert_eq!(height(src), plain, "{src:?}");
        }
        // строка из одного эмодзи — не выше обычной
        assert!((height("😀") - plain).abs() <= 1.0);
    }

    #[test]
    fn closed_spoiler_covers_selected_newline() {
        let ctx = eframe::egui::Context::default();
        t::install_for_test(&ctx);
        let mut out = ctx.run_ui(Default::default(), |ui| {
            message(
                ui,
                1,
                "||секрет\nещё||",
                t::font(15.0),
                t::p().text,
                &Spoilers::default(),
                &[],
                true,
                None,
            );
        });
        out.textures_delta.clear();
        let text = out
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                eframe::egui::Shape::Text(text) if text.galley.text() == "секрет\nещё" => {
                    Some(text)
                }
                _ => None,
            })
            .unwrap();
        let row = &text.galley.rows[0];
        assert!(row.ends_with_newline);
        let selection_right = text.pos.x + row.pos.x + row.size.x + row.height() / 2.0;
        assert!(out.shapes.iter().any(|shape| match &shape.shape {
            eframe::egui::Shape::Rect(rect) =>
                rect.fill == t::p().surface_2
                    && rect.rect.top() == text.pos.y + row.pos.y
                    && rect.rect.right() >= selection_right,
            _ => false,
        }));
    }

    #[test]
    fn wrapped_label_copies_visible_text_and_handles_clicks() {
        check_wrapped_label(None);
    }

    #[test]
    fn edited_label_copies_only_visible_text() {
        check_wrapped_label(Some(1_700_000_000));
    }

    fn check_wrapped_label(edited: Option<i64>) {
        use eframe::egui::{
            Context, Event, FullOutput, Modifiers, OutputCommand, PointerButton, RawInput, Shape,
        };

        let ctx = Context::default();
        t::install_for_test(&ctx);
        let src = "**Текст** 🔥 ||секрет\nещё|| <https://a.ru>";
        let visible = markup::visible(src, &markup::parse(src));
        let render = |events, spoilers: &Spoilers, selectable| -> (FullOutput, Option<Click>) {
            let mut click = None;
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(100.0, 200.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    click = message(
                        ui,
                        1,
                        src,
                        t::font(15.0),
                        t::p().text,
                        spoilers,
                        &[],
                        selectable,
                        edited,
                    );
                },
            );
            out.textures_delta.clear();
            (out, click)
        };
        let frame = |events, spoilers: &Spoilers| render(events, spoilers, true);
        let mut spoilers = Spoilers::default();
        frame(vec![], &spoilers);
        let (out, _) = render(vec![], &spoilers, false);
        let rendered = if edited.is_some() {
            format!("{visible} (изменено)")
        } else {
            visible.clone()
        };
        let text = out
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Text(text) if text.galley.text() == rendered => Some(text),
                _ => None,
            })
            .expect("видимый текст одной галеей");
        let rows = Rows::new(&text.galley, text.pos);
        assert!(text.galley.rows.len() > 2);
        let layout = job(src);
        let first = rows.rects(&(0..1), 0.0).next().unwrap();
        let len = rendered.chars().count();
        let last = rows.rects(&(len - 1..len), 0.0).next().unwrap();
        let start = first.left_center() + vec2(0.5, 0.0);
        let end = last.right_center() - vec2(0.5, 0.0);
        if let Some(at) = edited {
            ctx.global_style_mut(|style| {
                style.interaction.tooltip_delay = 0.0;
                style.interaction.show_tooltips_only_when_still = false;
            });
            frame(vec![Event::PointerMoved(end)], &spoilers);
            let (out, _) = frame(vec![], &spoilers);
            let tooltip = crate::chat::edited_tooltip(at);
            assert!(out.shapes.iter().any(|shape| {
                matches!(&shape.shape, Shape::Text(text) if text.galley.text() == tooltip)
            }));
        }
        let button = |pos, pressed| Event::PointerButton {
            pos,
            pressed,
            button: PointerButton::Primary,
            modifiers: Modifiers::NONE,
        };
        frame(
            vec![Event::PointerMoved(start), button(start, true)],
            &spoilers,
        );
        frame(vec![Event::PointerMoved(end)], &spoilers);
        let (_, click) = frame(vec![button(end, false)], &spoilers);
        assert_eq!(click, None);
        let (out, _) = frame(vec![Event::Copy], &spoilers);
        assert_eq!(
            out.platform_output.commands,
            [OutputCommand::CopyText(visible)]
        );

        let click_at = |pos, spoilers: &Spoilers| {
            frame(vec![Event::PointerMoved(pos), button(pos, true)], spoilers);
            frame(vec![button(pos, false)], spoilers).1
        };
        let spoiler = rows
            .rects(&layout.spoilers[0].0, 0.0)
            .last()
            .unwrap()
            .center();
        assert_eq!(click_at(spoiler, &spoilers), Some(Click::Spoiler(0)));
        spoilers.toggle(1, 0);
        assert_eq!(click_at(spoiler, &spoilers), Some(Click::Spoiler(0)));
        let link = rows.rects(&layout.links[0].0, 0.0).last().unwrap().center();
        assert_eq!(
            click_at(link, &spoilers),
            Some(Click::Link("https://a.ru".into()))
        );
    }
}

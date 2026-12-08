//! Разметка сообщений. Диапазоны прогонов относятся к байтам исходного текста.

use std::ops::Range;

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub code: bool,
    pub block: bool,
    pub quote: bool,
    pub link: bool,
    pub spoiler: Option<u16>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Run {
    pub src: Range<usize>,
    pub marker: bool,
    pub style: Style,
}

pub fn parse(src: &str) -> Vec<Run> {
    Parser::new(src).parse(false)
}

pub fn parse_truncated(src: &str) -> Vec<Run> {
    Parser::new(src).parse(src.ends_with('…'))
}

pub fn visible(src: &str, runs: &[Run]) -> String {
    runs.iter()
        .filter(|run| !run.marker)
        .map(|run| &src[run.src.clone()])
        .collect()
}

pub fn plain(src: &str) -> String {
    let mut text = String::new();
    let mut previous_spoiler = None;
    for run in parse(src) {
        if let Some(id) = run.style.spoiler {
            if previous_spoiler != Some(id) {
                text.push_str("[спойлер]");
            }
        } else if !run.marker {
            text.push_str(&src[run.src]);
        }
        previous_spoiler = run.style.spoiler;
    }
    text
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Delimiter {
    ItalicStar = 0,
    Bold,
    BoldItalic,
    ItalicUnderscore,
    Underline,
    Strike,
    Spoiler,
}

impl Delimiter {
    const INLINE: [Self; 6] = [
        Self::ItalicStar,
        Self::Bold,
        Self::BoldItalic,
        Self::ItalicUnderscore,
        Self::Underline,
        Self::Strike,
    ];
    const STARS: [Self; 3] = [Self::ItalicStar, Self::Bold, Self::BoldItalic];

    fn marker(self) -> &'static str {
        match self {
            Self::ItalicStar => "*",
            Self::Bold => "**",
            Self::BoldItalic => "***",
            Self::ItalicUnderscore => "_",
            Self::Underline => "__",
            Self::Strike => "~~",
            Self::Spoiler => "||",
        }
    }
}

#[derive(Clone, Copy)]
enum Edge {
    Open(Delimiter),
    Close(Delimiter),
}

struct Piece {
    run: Run,
    edge: Option<Edge>,
}

struct Parser<'a> {
    src: &'a str,
    pieces: Vec<Piece>,
    pending: [Option<usize>; 7],
    quote: bool,
    truncated: bool,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            pieces: Vec::new(),
            pending: [None; 7],
            quote: false,
            truncated: false,
        }
    }

    fn parse(mut self, truncated: bool) -> Vec<Run> {
        self.truncated = truncated;
        let mut start = 0;
        while let Some(ch) = self.src[start..].chars().next() {
            let rest = &self.src[start..];
            let end = match ch {
                '>' if rest.starts_with("> ") && self.before(start).is_none_or(|ch| ch == '\n') => {
                    self.quote = true;
                    self.push(start..start + 2, true, Style::default());
                    start + 2
                }
                '\\' if let Some(len) = escaped_marker(&rest[1..]) => {
                    self.push(start..start + 1, true, Style::default());
                    self.push(start + 1..start + 1 + len, false, Style::default());
                    start + 1 + len
                }
                '`' => self.code(start),
                '<' | 'h' if let Some(end) = self.link(start) => end,
                '*' | '_' | '~' | '|' => self.delimiters(start, ch),
                _ => {
                    let end = start + ch.len_utf8();
                    self.push(start..end, false, Style::default());
                    end
                }
            };
            start = end;
        }

        if truncated && let Some(open) = self.pending[Delimiter::Spoiler as usize] {
            self.pieces[open].edge = Some(Edge::Open(Delimiter::Spoiler));
        }
        self.finish()
    }

    fn push(&mut self, src: Range<usize>, marker: bool, mut style: Style) -> usize {
        let index = self.pieces.len();
        if !src.is_empty() {
            style.quote = self.quote;
            if self.quote && self.src[src.clone()].contains('\n') {
                self.quote = false;
            }
            self.pieces.push(Piece {
                run: Run { src, marker, style },
                edge: None,
            });
        }
        index
    }

    fn before(&self, pos: usize) -> Option<char> {
        self.src[..pos].chars().next_back()
    }

    fn delimiters(&mut self, start: usize, ch: char) -> usize {
        let end = start + repeated(&self.src[start..], ch as u8);
        let left = self.before(start);
        let right = self.src[end..].chars().next();
        let word = |ch: char| ch.is_alphanumeric() || ch == '_';
        let can_open =
            right.is_some_and(|ch| !ch.is_whitespace()) && (ch != '_' || !left.is_some_and(word));
        let can_close =
            left.is_some_and(|ch| !ch.is_whitespace()) && (ch != '_' || !right.is_some_and(word));
        let between_digits =
            left.is_some_and(|ch| ch.is_numeric()) && right.is_some_and(|ch| ch.is_numeric());

        let len = end - start;
        match (ch, len) {
            ('*', 1..=3) if !between_digits => {
                let mut pos = start;
                while can_close
                    && let Some(kind) = Delimiter::STARS[..end - pos]
                        .iter()
                        .copied()
                        .max_by_key(|kind| self.pending[*kind as usize])
                        .filter(|kind| self.pending[*kind as usize].is_some())
                {
                    let next = pos + kind.marker().len();
                    self.delimiter(kind, pos..next, false, true);
                    pos = next;
                }
                if pos < end {
                    self.delimiter(Delimiter::STARS[end - pos - 1], pos..end, can_open, false);
                }
            }
            ('_', 1) => {
                self.delimiter(Delimiter::ItalicUnderscore, start..end, can_open, can_close)
            }
            ('_', 2) => self.delimiter(Delimiter::Underline, start..end, can_open, can_close),
            ('~', 2) => self.delimiter(Delimiter::Strike, start..end, can_open, can_close),
            ('|', 2) => {
                let can_close = can_close || right.is_none_or(char::is_whitespace);
                self.delimiter(Delimiter::Spoiler, start..end, true, can_close);
            }
            ('|', 3 | 4) if can_close && self.pending[Delimiter::Spoiler as usize].is_some() => {
                // Соседние спойлеры могут встретиться на общей границе: ||a||||b||.
                self.delimiter(Delimiter::Spoiler, start..start + 2, false, true);
                return start + 2;
            }
            _ => {
                self.push(start..end, false, Style::default());
            }
        }
        end
    }

    fn delimiter(&mut self, kind: Delimiter, src: Range<usize>, can_open: bool, can_close: bool) {
        let index = self.push(src, false, Style::default());
        let slot = &mut self.pending[kind as usize];
        if can_close && let Some(open) = slot.take() {
            self.pieces[open].edge = Some(Edge::Open(kind));
            self.pieces[index].edge = Some(Edge::Close(kind));
            // Пересекающиеся строчные стили остаются буквальными. Спойлер
            // сопоставляется независимо: он может содержать и блоки кода.
            if kind != Delimiter::Spoiler {
                for other in Delimiter::INLINE {
                    let slot = &mut self.pending[other as usize];
                    if slot.is_some_and(|pos| pos > open) {
                        *slot = None;
                    }
                }
            }
        } else if can_open && (kind != Delimiter::Spoiler || slot.is_none()) {
            *slot = Some(index);
        }
    }

    fn code(&mut self, start: usize) -> usize {
        let len = repeated(&self.src[start..], b'`');
        let after = start + len;
        if let Some(close) = closing_ticks(self.src, after, len) {
            let block = len == 3;
            let style = Style {
                code: !block,
                block,
                ..Style::default()
            };
            let (body_start, body_end) = if block {
                for kind in Delimiter::INLINE {
                    self.pending[kind as usize] = None;
                }
                block_body(self.src, after..close)
            } else {
                (after, close)
            };
            self.push(start..body_start, true, style);
            if self.quote
                && let Some(newline) = self.src[body_start..body_end].find('\n')
            {
                let next_line = body_start + newline + 1;
                self.push(body_start..next_line, false, style);
                self.push(next_line..body_end, false, style);
            } else {
                self.push(body_start..body_end, false, style);
            }
            self.push(body_end..close + len, true, style);
            close + len
        } else if self.truncated
            && self.pending[Delimiter::Spoiler as usize].is_some()
            && (len == 3 || len == 1 && !self.src[after..].contains('\n'))
        {
            // Код внутри спойлера мог закрыться за обрезом сервера: `||` в
            // хвосте — часть кода, поэтому весь хвост остаётся в спойлере.
            self.push(start..self.src.len(), false, Style::default());
            self.src.len()
        } else {
            self.push(start..after, false, Style::default());
            after
        }
    }

    fn link(&mut self, start: usize) -> Option<usize> {
        let bracketed = self.src[start..].starts_with('<');
        if !bracketed && self.before(start).is_some_and(char::is_alphanumeric) {
            return None;
        }
        let url_start = start + usize::from(bracketed);
        let rest = &self.src[url_start..];
        let scheme_len = if rest.starts_with("https://") {
            8
        } else if rest.starts_with("http://") {
            7
        } else {
            return None;
        };
        let body_start = url_start + scheme_len;
        let body = &self.src[body_start..];
        let raw_end = body
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>' | '`' | '|'))
            .map_or(self.src.len(), |offset| body_start + offset);
        let end = if bracketed {
            if !self.src[raw_end..].starts_with('>') {
                return None;
            }
            raw_end
        } else {
            let end = body_start + url_tail(&self.src[body_start..raw_end]);
            let end = self.without_link_suffix(body_start, end);
            body_start + url_tail(&self.src[body_start..end])
        };
        if end == body_start {
            return None;
        }
        let style = Style {
            link: true,
            ..Style::default()
        };
        if bracketed {
            self.push(start..url_start, true, style);
        }
        self.push(url_start..end, false, style);
        if bracketed {
            self.push(end..end + 1, true, style);
        }
        Some(end + usize::from(bracketed))
    }

    fn without_link_suffix(&self, start: usize, mut end: usize) -> usize {
        // Снимаем только завершающие маркеры уже открытых стилей.
        // Внутренние маркеры URL остаются его частью.
        let mut pending = self.pending;
        for _ in Delimiter::INLINE {
            let Some(kind) = Delimiter::INLINE
                .into_iter()
                .filter(|kind| self.src[start..end].ends_with(kind.marker()))
                .filter(|kind| pending[*kind as usize].is_some())
                .max_by_key(|kind| pending[*kind as usize])
            else {
                break;
            };
            pending[kind as usize] = None;
            end -= kind.marker().len();
        }
        end
    }

    fn finish(self) -> Vec<Run> {
        let mut runs: Vec<Run> = Vec::new();
        let mut active = [false; 7];
        let mut spoiler = None;
        let mut next_spoiler = 0_u16;
        for Piece { mut run, edge } in self.pieces {
            if let Some(Edge::Open(kind)) = edge {
                active[kind as usize] = true;
                if kind == Delimiter::Spoiler {
                    spoiler = Some(next_spoiler);
                    next_spoiler = next_spoiler.saturating_add(1);
                }
            }
            run.marker |= edge.is_some();
            run.style.bold =
                active[Delimiter::Bold as usize] || active[Delimiter::BoldItalic as usize];
            run.style.italic = active[Delimiter::ItalicStar as usize]
                || active[Delimiter::ItalicUnderscore as usize]
                || active[Delimiter::BoldItalic as usize];
            run.style.underline = active[Delimiter::Underline as usize];
            run.style.strike = active[Delimiter::Strike as usize];
            run.style.spoiler = spoiler;
            if let Some(Edge::Close(kind)) = edge {
                active[kind as usize] = false;
                if kind == Delimiter::Spoiler {
                    spoiler = None;
                }
            }
            if !run.marker
                && let Some(last) = runs.last_mut()
                && !last.marker
                && last.style == run.style
            {
                last.src.end = run.src.end;
            } else {
                runs.push(run);
            }
        }
        runs
    }
}

fn repeated(src: &str, byte: u8) -> usize {
    src.bytes().take_while(|&current| current == byte).count()
}

fn escaped_marker(src: &str) -> Option<usize> {
    match src.as_bytes().first()? {
        byte @ (b'*' | b'_' | b'`') => Some(repeated(src, *byte)),
        b'~' if src.starts_with("~~") => Some(2),
        b'|' if src.starts_with("||") => Some(2),
        b'>' if src.starts_with("> ") => Some(2),
        b'<' if src.starts_with("<http://") || src.starts_with("<https://") => Some(1),
        b'\\' => Some(1),
        _ => None,
    }
}

fn closing_ticks(src: &str, mut pos: usize, len: usize) -> Option<usize> {
    let boundary: &[_] = match len {
        1 => &['`', '\n'],
        3 => &['`'],
        _ => return None,
    };
    // Успешный поиск поглощает просмотренный участок. Неудачный бывает
    // только один раз до конца строки (строчный код) или сообщения (блок).
    while let Some(offset) = src[pos..].find(boundary) {
        pos += offset;
        if src.as_bytes()[pos] == b'\n' {
            break;
        }
        let ticks = repeated(&src[pos..], b'`');
        if ticks == len {
            return Some(pos);
        }
        pos += ticks;
    }
    None
}

fn block_body(src: &str, body: Range<usize>) -> (usize, usize) {
    let mut start = body.start;
    let mut end = body.end;
    if let Some((header, _)) = src[body.clone()].split_once('\n')
        && header
            .trim_end_matches('\r')
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '+' | '#' | '.'))
    {
        start += header.len() + 1;
    }
    if src[start..end].ends_with('\n') {
        end -= 1;
        if src[start..end].ends_with('\r') {
            end -= 1;
        }
    }
    (start, end)
}

fn url_tail(body: &str) -> usize {
    let mut depth = 0_usize;
    let mut end = 0;
    for (pos, ch) in body.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            ')' | '.' | ',' | '!' | '?' | ':' | ';' => continue,
            _ => {}
        }
        end = pos + ch.len_utf8();
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn vis(src: &str) -> String {
        visible(src, &parse(src))
    }

    fn st(src: &str, word: &str) -> Style {
        let start = src.find(word).unwrap();
        let run = parse(src)
            .into_iter()
            .find(|run| !run.marker && run.src.contains(&start))
            .unwrap();
        assert!(run.src.end >= start + word.len(), "{word:?} in {src:?}");
        run.style
    }

    fn links(src: &str) -> Vec<&str> {
        parse(src)
            .into_iter()
            .filter(|run| !run.marker && run.style.link)
            .map(|run| &src[run.src])
            .collect()
    }

    #[test]
    fn inline_styles_and_nesting() {
        let src = "**ж** *к* __п__ ~~з~~";
        assert_eq!(vis(src), "ж к п з");
        assert!(st(src, "ж").bold);
        assert!(st(src, "к").italic);
        assert!(st(src, "п").underline);
        assert!(st(src, "з").strike);
        assert!(st("_x_", "x").italic);
        assert!(st("а*б*в", "б").italic);
        let combined = st("***x***", "x");
        assert!(combined.bold && combined.italic);
        let nested = st("__*x*__", "x");
        assert!(nested.underline && nested.italic);
        let nested_stars = st("**a *x***", "x");
        assert!(nested_stars.bold && nested_stars.italic);
        assert!(st("**a\nb**", "b").bold);
    }

    #[test]
    fn ordinary_text_stays_literal() {
        for src in [
            "snake_case_name",
            "a__b__c",
            "2*3*4",
            "a * b * c",
            "~5 мин",
            "**нет",
            "a || b",
            ">нет",
        ] {
            assert_eq!(vis(src), src);
            assert!(parse(src).iter().all(|run| run.style == Style::default()));
        }
    }

    #[test]
    fn code_is_opaque_and_inline_code_stops_at_newline() {
        assert_eq!(vis("`**x**`"), "**x**");
        let style = st("`**x**`", "x");
        assert!(style.code && !style.bold && !style.block);
        assert_eq!(vis("`a\nb`"), "`a\nb`");
        assert_eq!(vis("```rust\nfn x\n```"), "fn x");
        assert_eq!(vis("```\r\nfn x\r\n```"), "fn x");
        assert_eq!(vis("```x```"), "x");
        let block = "```\n> ||x|| **y** `z`\n```";
        assert_eq!(vis(block), "> ||x|| **y** `z`");
        let style = st(block, "x");
        assert!(style.block && !style.code && !style.quote && style.spoiler.is_none());
        assert_eq!(vis("**a ```x``` b**"), "**a x b**");
    }

    #[test]
    fn spoiler_ids_and_plain_text() {
        let src = "||a **b**|| и ||c||";
        assert_eq!(vis(src), "a b и c");
        assert_eq!(st(src, "a").spoiler, Some(0));
        assert_eq!(st(src, "b").spoiler, Some(0));
        assert!(st(src, "b").bold);
        assert_eq!(st(src, "c").spoiler, Some(1));
        assert_eq!(st("||a\nb||", "b").spoiler, Some(0));
        assert_eq!(st("||\na\n||", "a").spoiler, Some(0));
        let block = st("||a\n```\nx\n```\nb||", "x");
        assert!(block.block);
        assert_eq!(block.spoiler, Some(0));
        assert_eq!(plain("Ок ||секрет|| **да**"), "Ок [спойлер] да");
        assert_eq!(plain(src), "[спойлер] и [спойлер]");
        assert_eq!(plain("||https://a.ru||"), "[спойлер]");
        assert_eq!(plain("||a||||b||"), "[спойлер][спойлер]");
        assert_eq!(plain("||```\n```||"), "[спойлер]");
    }

    #[test]
    fn truncated_quote_keeps_the_whole_spoiler_hidden() {
        assert_eq!(vis("а ||секр"), "а ||секр");
        assert_eq!(parse_truncated("а ||секр"), parse("а ||секр"));
        let src = "а ||секр…";
        let runs = parse_truncated(src);
        assert_eq!(visible(src, &runs), "а секр…");
        assert_eq!(runs.last().unwrap().style.spoiler, Some(0));

        let src = "а || секрет…";
        assert_eq!(vis(src), src);
        assert_eq!(parse_truncated(src).last().unwrap().style.spoiler, Some(0));

        for src in ["||a `b|| c…", "||```\nsecret || more…"] {
            let runs = parse_truncated(src);
            let tail = src.find('|').unwrap() + 2;
            assert!(
                runs.iter()
                    .filter(|run| run.src.start >= tail)
                    .all(|run| run.style.spoiler == Some(0)),
                "{src:?}"
            );
            assert_eq!(
                parse_truncated(src.trim_end_matches('…')),
                parse(src.trim_end_matches('…'))
            );
        }
        // Код без спойлера и строчный код, закрытый переносом, — как в parse.
        for src in ["`a b…", "||a `b\nc|| d…"] {
            assert_eq!(parse_truncated(src), parse(src));
        }

        let src = "||первый|| а ||секр ||хвост…";
        let runs = parse_truncated(src);
        assert_eq!(runs.last().unwrap().style.spoiler, Some(1));
        assert!(
            runs.iter()
                .filter(|run| run.src.start >= src.find("секр").unwrap())
                .all(|run| run.style.spoiler == Some(1))
        );
    }

    #[test]
    fn quotes_and_escapes() {
        let src = "> цит\nобычн\n> ещё";
        assert_eq!(vis(src), "цит\nобычн\nещё");
        assert!(st(src, "цит").quote);
        assert!(!st(src, "обычн").quote);
        assert!(st(src, "ещё").quote);
        assert_eq!(vis(r"\*\*x\*\*"), "**x**");
        assert_eq!(vis(r"\**x**"), "**x**");
        assert_eq!(vis(r"\> цит"), "> цит");
        assert_eq!(vis(r"\\**x**"), r"\x");
    }

    #[test]
    fn links_keep_balanced_parentheses_and_are_opaque() {
        assert_eq!(links("см. https://a.ru/x)."), ["https://a.ru/x"]);
        assert_eq!(links("(https://a.ru/x_(y))"), ["https://a.ru/x_(y)"]);
        assert_eq!(links("https://a.ru/x.,!?:;)"), ["https://a.ru/x"]);
        assert_eq!(vis("<https://a.ru>"), "https://a.ru");
        assert_eq!(links("<https://a.ru>"), ["https://a.ru"]);
        let style = st("https://a.ru/__init__", "__init__");
        assert!(style.link && !style.underline);
        assert!(links("ftp://a `https://a.ru`").is_empty());
        assert!(links("```\nhttps://a.ru\n```").is_empty());
        assert_eq!(links("**https://a.ru**."), ["https://a.ru"]);
        assert!(st("**https://a.ru**.", "https://a.ru").bold);
        assert_eq!(links("||https://a.ru||"), ["https://a.ru"]);
    }

    #[test]
    fn jumbo_uses_visible_text() {
        for src in ["**😀**", "> 😀", "||😀||"] {
            assert!(crate::emoji::paint::jumbo(&vis(src)));
        }
    }

    fn assert_coverage(src: &str, runs: &[Run]) {
        let mut end = 0;
        for run in runs {
            assert_eq!(run.src.start, end);
            assert!(run.src.start < run.src.end);
            assert!(src.is_char_boundary(run.src.start) && src.is_char_boundary(run.src.end));
            end = run.src.end;
        }
        assert_eq!(end, src.len());
    }

    #[test]
    fn runs_cover_the_whole_source_on_utf8_boundaries() {
        for src in [
            "",
            "я**😀**ё __д__",
            "> цитата\nобычно",
            "\\*я* \\||x|| ||🌍\n**да**||",
            "```rust\n🦀ж\n```<https://a.ru/я_(😀)>",
            "а ||секр…",
        ] {
            for runs in [parse(src), parse_truncated(src)] {
                assert_coverage(src, &runs);
            }
        }
        let src = "> **😀** \\* <https://a.ru> ```rust\nx\n```";
        let markers: Vec<_> = parse(src)
            .into_iter()
            .filter(|run| run.marker)
            .map(|run| &src[run.src])
            .collect();
        assert_eq!(
            markers,
            ["> ", "**", "**", "\\", "<", ">", "```rust\n", "\n```"]
        );
    }

    #[test]
    fn long_marker_sequences_parse_quickly() {
        for src in ["*".repeat(4000), "||a".repeat(1300), "`".repeat(4000)] {
            let started = Instant::now();
            let runs = parse(&src);
            assert!(started.elapsed() < Duration::from_millis(200));
            assert_coverage(&src, &runs);
        }
    }
}

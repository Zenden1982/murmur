//! Переход к старому сообщению: «окно» — непрерывный участок истории отдельно от основной ленты. Здесь — чистая логика:
//! где у загруженной страницы края истории и когда окно можно слить с основной лентой, не оставив незаметного пропуска.

use proto::Message;

/// С какой стороны догружается окно.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Older,
    Newer,
}

/// Что делать с окном после загрузки страницы новее него.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    /// Между окном и основной лентой пропуска нет.
    Merge,
    /// Пока неизвестно: окно остаётся, догружать дальше.
    Keep,
    /// История кончилась, а списки не пересеклись (например, сообщение на границе удалили): обновить последние
    /// сообщения и ещё раз загрузить всё, что новее окна.
    CheckTail,
}

/// `window` и `main` — списки по возрастанию id. Окно непрерывно, основная лента — до сообщения `solid`: дальше, пока идёт
/// дочитка после обрыва связи, возможен пропуск (`i64::MAX` — пропусков нет). `newer_page_full` — полной ли была последняя страница новее
/// окна (None — её не загружали), `tail_checked` — она загружена уже после обновления последних сообщений.
pub fn join(window: &[Message], main: &[Message], solid: i64, newer_page_full: Option<bool>, tail_checked: bool) -> Join {
    let (Some(first), Some(last)) = (window.first(), window.last()) else { return Join::Keep };
    if first.id <= solid && main.first().is_some_and(|m| last.id >= m.id) {
        return Join::Merge;
    }
    match (newer_page_full, tail_checked) {
        (Some(false), true) => Join::Merge,
        (Some(false), false) => Join::CheckTail,
        _ => Join::Keep,
    }
}

/// Края истории на странице «вокруг `target`» (до `half` сообщений с каждой стороны): (начало, конец).
/// Считать по ответу сервера, пока из него ничего не убрано.
pub fn edges(page: &[Message], target: i64, half: usize) -> (bool, bool) {
    let older = page.iter().filter(|m| m.id < target).count();
    let newer = page.iter().filter(|m| m.id > target).count();
    (older < half, newer < half)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(ids: impl IntoIterator<Item = i64>) -> Vec<Message> {
        let msg = |id| serde_json::from_value(serde_json::json!({ "id": id, "channel_id": 1, "author": { "id": 1, "name": "a" }, "content": "", "created_at": 0 })).unwrap();
        ids.into_iter().map(msg).collect()
    }

    #[test]
    fn join_rules() {
        let window = list(10..=20);
        for (main, full, checked, want) in [
            // ниже — лента без пропусков; с пропуском — join_with_gap
            (list(20..=30), None, false, Join::Merge),
            (list(15..=30), Some(true), false, Join::Merge),
            (list(21..=30), None, false, Join::Keep),
            (list(40..=50), Some(true), false, Join::Keep),
            (list(40..=50), Some(false), false, Join::CheckTail),
            (list(40..=50), Some(false), true, Join::Merge),
            (list(40..=50), Some(true), true, Join::Keep),
            (list([]), None, false, Join::Keep),
            (list([]), Some(false), false, Join::CheckTail),
            (list([]), Some(false), true, Join::Merge),
        ] {
            let first = main.first().map(|m| m.id);
            assert_eq!(join(&window, &main, i64::MAX, full, checked), want, "лента с {first:?}, {full:?}, {checked}");
        }
    }

    /// Основная лента непрерывна только до 8 (`solid`), дальше — пропуск.
    #[test]
    fn join_with_gap() {
        let window = list(10..=20);
        let main = || list([5, 6, 7, 8, 15, 16]);
        assert_eq!(join(&window, &main(), 8, None, false), Join::Keep, "окно внутри пропуска");
        assert_eq!(join(&window, &main(), 8, Some(false), false), Join::CheckTail);
        assert_eq!(join(&window, &main(), 8, Some(false), true), Join::Merge);
        assert_eq!(join(&window, &list([5, 12, 30]), 12, None, false), Join::Merge, "пересеклось с непрерывной частью");
    }

    #[test]
    fn edges_by_half() {
        assert_eq!(edges(&list(75..=125), 100, 25), (false, false));
        assert_eq!(edges(&list(76..=125), 100, 25), (true, false));
        assert_eq!(edges(&list(75..=124), 100, 25), (false, true));
        assert_eq!(edges(&list([100]), 100, 25), (true, true));
    }
}

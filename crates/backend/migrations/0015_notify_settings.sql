-- Настройки уведомлений на пользователя (C1): уровень и заглушение для сервера или канала.
-- Канал важнее сервера. В ЛС записывается только заглушение: level и suppress_everyone у неё не пишутся.
-- muted_until: NULL — не заглушено, 0 — навсегда, иначе unix-секунды конца.
CREATE TABLE notify_settings (
    user_id           INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    kind              TEXT    NOT NULL CHECK (kind IN ('server', 'channel')),
    target_id         INTEGER NOT NULL,
    level             TEXT CHECK (level IN ('all', 'mentions', 'none')),
    muted_until       INTEGER,
    suppress_everyone INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (user_id, kind, target_id)
);
CREATE INDEX notify_settings_user ON notify_settings(user_id);

-- Сервер или канал удалён — строки настроек не остаются. Уход с сервера строки сохраняет
-- (вернёшься — заглушения на месте), клиент их просто не показывает.
CREATE TRIGGER notify_settings_server_gone AFTER DELETE ON servers BEGIN
    DELETE FROM notify_settings WHERE kind = 'server' AND target_id = old.id;
END;

CREATE TRIGGER notify_settings_channel_gone AFTER DELETE ON channels BEGIN
    DELETE FROM notify_settings WHERE kind = 'channel' AND target_id = old.id;
END;

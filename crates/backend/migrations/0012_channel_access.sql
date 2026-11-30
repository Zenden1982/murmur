-- Роли, этап 2: доступ к каналам и категориям. Права-переопределения для роли или человека, связь канала с категорией.
-- Существующие таблицы не пересобираются (миграция идёт в транзакции с включёнными внешними ключами).
-- То, что роль принадлежит серверу объекта, а человек — его участник, внешние ключи не гарантируют: это проверяет бэкенд.

CREATE TABLE channel_overwrites (
    channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    role_id    INTEGER REFERENCES server_roles(id) ON DELETE CASCADE,
    user_id    INTEGER REFERENCES users(id) ON DELETE CASCADE,
    allow      INTEGER NOT NULL DEFAULT 0,
    deny       INTEGER NOT NULL DEFAULT 0,
    CHECK ((role_id IS NULL) <> (user_id IS NULL)),
    CHECK (allow & deny = 0)
);
CREATE UNIQUE INDEX channel_overwrites_role ON channel_overwrites(channel_id, role_id) WHERE role_id IS NOT NULL;
CREATE UNIQUE INDEX channel_overwrites_user ON channel_overwrites(channel_id, user_id) WHERE user_id IS NOT NULL;
CREATE INDEX channel_overwrites_by_role ON channel_overwrites(role_id) WHERE role_id IS NOT NULL;
CREATE INDEX channel_overwrites_by_user ON channel_overwrites(user_id) WHERE user_id IS NOT NULL;

CREATE TABLE category_overwrites (
    category_id INTEGER NOT NULL REFERENCES channel_categories(id) ON DELETE CASCADE,
    role_id     INTEGER REFERENCES server_roles(id) ON DELETE CASCADE,
    user_id     INTEGER REFERENCES users(id) ON DELETE CASCADE,
    allow       INTEGER NOT NULL DEFAULT 0,
    deny        INTEGER NOT NULL DEFAULT 0,
    CHECK ((role_id IS NULL) <> (user_id IS NULL)),
    CHECK (allow & deny = 0)
);
CREATE UNIQUE INDEX category_overwrites_role ON category_overwrites(category_id, role_id) WHERE role_id IS NOT NULL;
CREATE UNIQUE INDEX category_overwrites_user ON category_overwrites(category_id, user_id) WHERE user_id IS NOT NULL;
CREATE INDEX category_overwrites_by_role ON category_overwrites(role_id) WHERE role_id IS NOT NULL;
CREATE INDEX category_overwrites_by_user ON category_overwrites(user_id) WHERE user_id IS NOT NULL;

-- 1 — права канала меняются вместе с категорией. Каналы в категории связаны (наборы прав пока пусты, видимость не меняется);
-- каналы без категории и ЛС (server_id NULL) — нет.
ALTER TABLE channels ADD COLUMN perms_synced INTEGER NOT NULL DEFAULT 0;
UPDATE channels SET perms_synced = 1 WHERE server_id IS NOT NULL AND category_id IS NOT NULL;

-- @everyone: VIEW_CHANNEL (65536) | READ_HISTORY (131072) — всем остаётся видно всё, что видно сейчас.
UPDATE server_roles SET permissions = permissions | 196608 WHERE is_default = 1;

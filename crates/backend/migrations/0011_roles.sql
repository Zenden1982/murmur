-- Роли, этап 1: у человека несколько ролей, @everyone даёт базовые права всем, владелец — по servers.owner_id.
-- Роль «Владелец» (position 3) исчезает: владелец определяется owner_id, а его role_id указывает на @everyone.
-- Свои роли до этой миграции создать было нельзя, поэтому position 3 есть только у «Владельца».

ALTER TABLE server_roles ADD COLUMN color INTEGER;
ALTER TABLE server_roles ADD COLUMN hoist INTEGER NOT NULL DEFAULT 0;

CREATE TABLE server_member_roles (
    server_id INTEGER NOT NULL,
    user_id   INTEGER NOT NULL,
    role_id   INTEGER NOT NULL REFERENCES server_roles(id) ON DELETE CASCADE,
    PRIMARY KEY (server_id, user_id, role_id),
    FOREIGN KEY (server_id, user_id) REFERENCES server_members(server_id, user_id) ON DELETE CASCADE
);
CREATE INDEX server_member_roles_role ON server_member_roles(role_id);

-- Прежняя единственная роль человека (кроме @everyone и «Владельца») становится выданной ролью.
INSERT INTO server_member_roles (server_id, user_id, role_id)
SELECT m.server_id, m.user_id, m.role_id
FROM server_members m
JOIN server_roles r ON r.id = m.role_id
WHERE r.is_default = 0 AND r.position <> 3;

-- Владелец: role_id -> @everyone своего сервера, роль «Владелец» удаляется.
UPDATE server_members
SET role_id = (SELECT e.id FROM server_roles e WHERE e.server_id = server_members.server_id AND e.is_default = 1)
WHERE role_id IN (SELECT id FROM server_roles WHERE position = 3);

DELETE FROM server_roles WHERE position = 3;

-- @everyone: новое имя и права по умолчанию 65024 (SEND_MESSAGES … STREAM) сверх прежних.
UPDATE server_roles SET name = '@everyone', permissions = permissions | 65024 WHERE is_default = 1;

-- Откуда вложение: 'gif' — из поиска GIF, NULL — своя загрузка.
ALTER TABLE attachments ADD COLUMN source TEXT;

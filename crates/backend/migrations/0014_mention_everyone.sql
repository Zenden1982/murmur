-- Право «Упоминать @все» (262144): бит получают роли с ADMINISTRATOR (256), MANAGE_SERVER (64) или
-- MANAGE_MESSAGES (128) — админ-подобные уже решают, что происходит в канале. Роль @everyone — без бита:
-- любой участник не должен будить весь сервер.

UPDATE server_roles SET permissions = permissions | 262144 WHERE is_default = 0 AND permissions & (256 | 64 | 128) != 0;

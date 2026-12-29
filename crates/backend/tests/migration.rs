//! Миграция 0003: нынешние данные переезжают на сервер №1.

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

async fn pool() -> sqlx::SqlitePool {
    let opts: SqliteConnectOptions = "sqlite::memory:".parse().unwrap();
    SqlitePoolOptions::new().max_connections(1).connect_with(opts.foreign_keys(true)).await.unwrap()
}

#[tokio::test]
async fn migration_moves_existing_data() {
    let pool = pool().await;
    let m = sqlx::migrate!("./migrations");
    m.run_to(2, &pool).await.unwrap();
    for (id, name, admin) in [(1, "okabe", 1), (2, "kurisu", 0), (3, "daru", 0)] {
        sqlx::query("INSERT INTO users (id, name, password_hash, is_admin, created_at) VALUES (?, ?, 'x', ?, 0)")
            .bind(id).bind(name).bind(admin).execute(&pool).await.unwrap();
    }
    sqlx::query("INSERT INTO channels (id, name, kind, created_at) VALUES (5, 'General', 'voice', 0), (9, 'general', 'text', 0)")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO invites (code, created_by, uses_left, created_at) VALUES ('ABC', 1, 1, 0)").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO messages (channel_id, author_id, content, created_at) VALUES (9, 2, 'hi', 0)").execute(&pool).await.unwrap();

    m.run(&pool).await.unwrap();

    let (sid, owner): (i64, i64) = sqlx::query_as("SELECT id, owner_id FROM servers").fetch_one(&pool).await.unwrap();
    assert_eq!((sid, owner), (1, 1));
    let roles: Vec<(String, i64, i64)> =
        sqlx::query_as("SELECT name, position, permissions FROM server_roles WHERE server_id = 1 ORDER BY position DESC")
            .fetch_all(&pool).await.unwrap();
    assert_eq!(roles.iter().map(|r| r.1).collect::<Vec<_>>(), vec![2, 1, 0]);
    // 0010: модератору (и выше) — MANAGE_MESSAGES (128); 0011: @everyone получает 65024, «Владельца» больше нет;
    // 0012: @everyone получает ещё VIEW_CHANNEL | READ_HISTORY (196608);
    // 0014: админ-подобным (тут «Модератор» с битом 128) — MENTION_EVERYONE (262144), @everyone — без
    assert_eq!((roles[1].2, roles[2].2), (15 | 128 | 262144, 1 | 65024 | 196608));
    assert_eq!(roles[0].2 & 128, 128);
    let members: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT m.user_id, r.position FROM server_members m JOIN server_roles r ON r.id = m.role_id WHERE m.server_id = 1 ORDER BY m.user_id",
    )
    .fetch_all(&pool).await.unwrap();
    assert_eq!(members, vec![(1, 0), (2, 0), (3, 0)]);
    let chans: Vec<(i64, i64, i64)> =
        sqlx::query_as("SELECT id, server_id, position FROM channels ORDER BY id").fetch_all(&pool).await.unwrap();
    assert_eq!(chans, vec![(5, 1, 0), (9, 1, 1)]);
    let inv: i64 = sqlx::query_scalar("SELECT server_id FROM invites WHERE code = 'ABC'").fetch_one(&pool).await.unwrap();
    assert_eq!(inv, 1);
    let msgs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages").fetch_one(&pool).await.unwrap();
    assert_eq!(msgs, 1);
}

#[tokio::test]
async fn migration_admins_become_server_admins() {
    let pool = pool().await;
    let m = sqlx::migrate!("./migrations");
    m.run_to(2, &pool).await.unwrap();
    sqlx::query("INSERT INTO users (id, name, password_hash, is_admin, created_at) VALUES (1, 'a', 'x', 0, 0), (2, 'b', 'x', 1, 0), (3, 'c', 'x', 1, 0)")
        .execute(&pool).await.unwrap();
    m.run(&pool).await.unwrap();
    let owner: i64 = sqlx::query_scalar("SELECT owner_id FROM servers WHERE id = 1").fetch_one(&pool).await.unwrap();
    assert_eq!(owner, 2, "владелец — первый админ инстанса");
    let pos: Vec<i64> = sqlx::query_scalar(
        "SELECT r.position FROM server_members m JOIN server_roles r ON r.id = m.role_id ORDER BY m.user_id",
    )
    .fetch_all(&pool).await.unwrap();
    assert_eq!(pos, vec![0, 0, 2]);
}

#[tokio::test]
async fn migration_on_empty_db() {
    let pool = pool().await;
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM servers").fetch_one(&pool).await.unwrap();
    assert_eq!(n, 0);
}

/// Сервер на схеме 0010: владелец (u1), админ (u2), модератор (u3), участник (u4). Возвращает id серверной роли по позиции.
async fn old_server(pool: &sqlx::SqlitePool) -> sqlx::migrate::Migrator {
    let m = sqlx::migrate!("./migrations");
    m.run_to(10, pool).await.unwrap();
    for id in 1..=4 {
        sqlx::query("INSERT INTO users (id, name, password_hash, is_admin, created_at) VALUES (?, ?, 'x', ?, 0)")
            .bind(id).bind(format!("u{id}")).bind(if id == 1 { 1 } else { 0 }).execute(pool).await.unwrap();
    }
    sqlx::query("INSERT INTO servers (id, name, owner_id, created_at) VALUES (1, 's', 1, 0)").execute(pool).await.unwrap();
    for (name, pos, perms, def) in [("Владелец", 3, 255, 0), ("Админ", 2, 255, 0), ("Модератор", 1, 143, 0), ("Участник", 0, 1, 1)] {
        sqlx::query("INSERT INTO server_roles (server_id, name, position, permissions, is_default) VALUES (1, ?, ?, ?, ?)")
            .bind(name).bind(pos).bind(perms).bind(def).execute(pool).await.unwrap();
    }
    for (uid, pos) in [(1, 3), (2, 2), (3, 1), (4, 0)] {
        sqlx::query("INSERT INTO server_members (server_id, user_id, role_id, joined_at) VALUES (1, ?, (SELECT id FROM server_roles WHERE server_id = 1 AND position = ?), 0)")
            .bind(uid).bind(pos).execute(pool).await.unwrap();
    }
    m
}

#[tokio::test]
async fn migration_0011_keeps_effective_perms() {
    let pool = pool().await;
    let m = old_server(&pool).await;
    let old: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT m.user_id, r.permissions FROM server_members m JOIN server_roles r ON r.id = m.role_id ORDER BY m.user_id",
    ).fetch_all(&pool).await.unwrap();
    m.run(&pool).await.unwrap();
    // по-новому: OR @everyone + выданные роли; владелец (owner_id) — ALL
    let new: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT m.user_id,
                CASE WHEN m.user_id = s.owner_id THEN 65535 ELSE
                    (SELECT e.permissions FROM server_roles e WHERE e.server_id = m.server_id AND e.is_default = 1)
                    | COALESCE((SELECT SUM(DISTINCT r.permissions) FROM server_member_roles mr JOIN server_roles r ON r.id = mr.role_id
                                WHERE mr.server_id = m.server_id AND mr.user_id = m.user_id), 0)
                END
         FROM server_members m JOIN servers s ON s.id = m.server_id ORDER BY m.user_id",
    ).fetch_all(&pool).await.unwrap();
    assert_eq!(old.len(), 4);
    for ((uid, o), (uid2, n)) in old.iter().zip(&new) {
        assert_eq!(uid, uid2);
        assert_eq!(n & 255, o & 255, "управленческие права u{uid} не изменились");
        if *uid == 1 {
            assert_eq!(*n, 65535);
        } else {
            // 0014 добавила MENTION_EVERYONE (262144) ролям с ADMINISTRATOR/MANAGE_SERVER/MANAGE_MESSAGES
            let mention = i64::from(o & (256 | 64 | 128) != 0) * 262144;
            let want = 65024 | 196608 | mention;
            assert_eq!(n & !255, want, "u{uid}: базовые права");
        }
    }
}

#[tokio::test]
async fn migration_0011_drops_owner_role_keeps_members() {
    let pool = pool().await;
    let m = old_server(&pool).await;
    m.run(&pool).await.unwrap();
    let owners: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM server_roles WHERE position = 3").fetch_one(&pool).await.unwrap();
    assert_eq!(owners, 0);
    let members: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM server_members").fetch_one(&pool).await.unwrap();
    assert_eq!(members, 4);
    let (is_def,): (i64,) = sqlx::query_as("SELECT r.is_default FROM server_members m JOIN server_roles r ON r.id = m.role_id WHERE m.user_id = 1")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(is_def, 1, "role_id владельца — @everyone");
    let granted: Vec<(i64, i64)> = sqlx::query_as("SELECT user_id, role_id FROM server_member_roles ORDER BY user_id")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(granted.iter().map(|g| g.0).collect::<Vec<_>>(), vec![2, 3], "админ и модератор сохранили роли, владелец и участник — без выданных");
}

#[tokio::test]
async fn migration_0011_everyone_renamed() {
    let pool = pool().await;
    let m = old_server(&pool).await;
    m.run(&pool).await.unwrap();
    let (name, perms): (String, i64) = sqlx::query_as("SELECT name, permissions FROM server_roles WHERE is_default = 1")
        .fetch_one(&pool).await.unwrap();
    assert_eq!((name.as_str(), perms), ("@everyone", 1 | 65024 | 196608));
}

/// Сервер на схеме 0011 с категорией, каналами внутри и вне неё, своей ролью и каналом ЛС.
async fn server_0011(pool: &sqlx::SqlitePool) -> sqlx::migrate::Migrator {
    let m = old_server(pool).await;
    m.run_to(11, pool).await.unwrap();
    sqlx::query("INSERT INTO server_roles (id, server_id, name, position, permissions, is_default) VALUES (50, 1, 'Свои', 1, 4099, 0)")
        .execute(pool).await.unwrap();
    sqlx::query("INSERT INTO channel_categories (id, server_id, name, position) VALUES (7, 1, 'Кат', 0)").execute(pool).await.unwrap();
    for (id, name, cat) in [(21, "a", Some(7)), (22, "b", Some(7)), (23, "c", None)] {
        sqlx::query("INSERT INTO channels (id, name, kind, created_at, server_id, category_id) VALUES (?, ?, 'text', 0, 1, ?)")
            .bind(id).bind(name).bind(cat).execute(pool).await.unwrap();
    }
    // канал ЛС: server_id NULL
    sqlx::query("INSERT INTO channels (id, name, kind, created_at) VALUES (30, 'dm', 'text', 0)").execute(pool).await.unwrap();
    m
}

#[tokio::test]
async fn migration_0012_keeps_everyone_access() {
    let pool = pool().await;
    let m = server_0011(&pool).await;
    let before: Vec<(i64, i64)> = sqlx::query_as("SELECT id, permissions FROM server_roles ORDER BY id").fetch_all(&pool).await.unwrap();
    m.run(&pool).await.unwrap();
    let after: Vec<(i64, i64, i64)> =
        sqlx::query_as("SELECT id, permissions, is_default FROM server_roles ORDER BY id").fetch_all(&pool).await.unwrap();
    assert_eq!(before.len(), after.len());
    for ((id, old), (id2, new, def)) in before.iter().zip(&after) {
        assert_eq!(id, id2);
        let mut want = if *def == 1 { old | 196608 } else { *old };
        if *def == 0 && old & (256 | 64 | 128) != 0 {
            want |= 262144; // 0014: бит «Упоминать @все» — админ-подобным ролям
        }
        assert_eq!(*new, want, "роль {id}");
    }
    assert!(after.iter().any(|r| r.1 == 4099), "своя роль не изменилась");
    for t in ["channel_overwrites", "category_overwrites"] {
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {t}"))).fetch_one(&pool).await.unwrap();
        assert_eq!(n, 0, "{t}: строк прав нет");
    }
    let synced: Vec<(i64, i64)> = sqlx::query_as("SELECT id, perms_synced FROM channels ORDER BY id").fetch_all(&pool).await.unwrap();
    assert_eq!(synced, vec![(21, 1), (22, 1), (23, 0), (30, 0)]);
    let fk: Vec<(String, i64, String, i64)> = sqlx::query_as("PRAGMA foreign_key_check").fetch_all(&pool).await.unwrap();
    assert!(fk.is_empty(), "{fk:?}");
}

#[tokio::test]
async fn migration_0012_constraints() {
    let pool = pool().await;
    let m = server_0011(&pool).await;
    m.run(&pool).await.unwrap();
    let role = 50;
    let ins = |t: &'static str, obj: i64, r: Option<i64>, u: Option<i64>, allow: i64, deny: i64| {
        let pool = pool.clone();
        async move {
            let col = if t == "channel_overwrites" { "channel_id" } else { "category_id" };
            sqlx::query(sqlx::AssertSqlSafe(format!("INSERT INTO {t} ({col}, role_id, user_id, allow, deny) VALUES (?, ?, ?, ?, ?)")))
                .bind(obj).bind(r).bind(u).bind(allow).bind(deny).execute(&pool).await
        }
    };
    for (t, obj) in [("channel_overwrites", 21), ("category_overwrites", 7)] {
        assert!(ins(t, obj, Some(role), Some(2), 1, 0).await.is_err(), "{t}: обе цели");
        assert!(ins(t, obj, None, None, 1, 0).await.is_err(), "{t}: нет цели");
        assert!(ins(t, obj, Some(role), None, 3, 1).await.is_err(), "{t}: allow & deny != 0");
        ins(t, obj, Some(role), None, 65536, 0).await.unwrap();
        assert!(ins(t, obj, Some(role), None, 1, 0).await.is_err(), "{t}: повтор роли");
        ins(t, obj, None, Some(2), 0, 65536).await.unwrap();
        assert!(ins(t, obj, None, Some(2), 1, 0).await.is_err(), "{t}: повтор человека");
    }
    let count = |t: &'static str| {
        let pool = pool.clone();
        async move { sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {t}"))).fetch_one(&pool).await.unwrap() }
    };
    assert_eq!((count("channel_overwrites").await, count("category_overwrites").await), (2, 2));
    // удаление роли убирает её строки
    sqlx::query("DELETE FROM server_roles WHERE id = ?").bind(role).execute(&pool).await.unwrap();
    assert_eq!((count("channel_overwrites").await, count("category_overwrites").await), (1, 1));
    // удаление человека
    sqlx::query("DELETE FROM users WHERE id = 2").execute(&pool).await.unwrap();
    assert_eq!((count("channel_overwrites").await, count("category_overwrites").await), (0, 0));
    // удаление канала и категории
    ins("channel_overwrites", 22, None, Some(3), 1, 0).await.unwrap();
    ins("category_overwrites", 7, None, Some(3), 1, 0).await.unwrap();
    sqlx::query("DELETE FROM channels WHERE id = 22").execute(&pool).await.unwrap();
    sqlx::query("DELETE FROM channel_categories WHERE id = 7").execute(&pool).await.unwrap();
    assert_eq!((count("channel_overwrites").await, count("category_overwrites").await), (0, 0));
}

/// Миграция 0014: бит «Упоминать @все» (262144) — ролям с ADMINISTRATOR (256), MANAGE_SERVER (64) или
/// MANAGE_MESSAGES (128); @everyone и роли без этих прав — без бита.
#[tokio::test]
async fn migration_0014_mention_everyone() {
    let pool = pool().await;
    let m = server_0011(&pool).await;
    m.run_to(13, &pool).await.unwrap();
    for (name, perms) in [("Цензор", 128), ("Строитель", 64), ("Босс", 256), ("Завхоз", 513)] {
        sqlx::query("INSERT INTO server_roles (server_id, name, position, permissions, is_default) VALUES (1, ?, 5, ?, 0)")
            .bind(name)
            .bind(perms)
            .execute(&pool)
            .await
            .unwrap();
    }
    let before: Vec<(String, i64, i64)> =
        sqlx::query_as("SELECT name, permissions, is_default FROM server_roles ORDER BY id").fetch_all(&pool).await.unwrap();
    m.run(&pool).await.unwrap();
    let after: Vec<(String, i64, i64)> =
        sqlx::query_as("SELECT name, permissions, is_default FROM server_roles ORDER BY id").fetch_all(&pool).await.unwrap();
    assert_eq!(before.len(), after.len());
    for ((name, old, def), (name2, new, def2)) in before.iter().zip(&after) {
        assert_eq!((name.as_str(), *def), (name2.as_str(), *def2));
        let want = if *def == 0 && old & (256 | 64 | 128) != 0 { old | 262144 } else { *old };
        assert_eq!(*new, want, "роль {name}");
    }
    let perms = |name: &str| after.iter().find(|r| r.0 == name).unwrap().1;
    assert!(perms("Админ") & 262144 != 0 && perms("Модератор") & 262144 != 0, "админ-подобные — с битом");
    assert!(perms("@everyone") & 262144 == 0 && perms("Завхоз") & 262144 == 0, "@everyone и роль без прав — без бита");
}

#[tokio::test]
async fn old_migrator_refuses_new_db() {
    let pool = pool().await;
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    // «прежний образ»: только миграции 1–11, байты копируются как есть, чтобы суммы совпали
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let dir = std::env::temp_dir().join(format!("murmur-old-migrations-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for entry in std::fs::read_dir(&src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name[..4].parse::<u32>().is_ok_and(|n| n <= 11) {
            std::fs::copy(entry.path(), dir.join(&name)).unwrap();
        }
    }
    let old = sqlx::migrate::Migrator::new(dir.as_path()).await;
    std::fs::remove_dir_all(&dir).unwrap();
    let res = old.unwrap().run(&pool).await;
    assert!(matches!(res, Err(sqlx::migrate::MigrateError::VersionMissing(12))), "{res:?}");
}

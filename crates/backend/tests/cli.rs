//! Команда `backend reset-password` — запуск настоящего файла.

use std::{
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

/// Папка для базы; удаляется в конце теста.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        static N: AtomicUsize = AtomicUsize::new(0);
        let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("murmur-test-cli-{}-{started}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }
    fn db(&self) -> PathBuf {
        self.0.join("app.db")
    }
    fn url(&self) -> String {
        format!("sqlite://{}", self.db().display().to_string().replace('\\', "/"))
    }
    /// Сброс с самым подробным журналом.
    fn reset(&self, name: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_backend"))
            .args(["reset-password", "--database-url", &self.url(), "--", name])
            .env("RUST_LOG", "trace")
            .output()
            .unwrap()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Весь вывод: и stdout, и stderr.
fn all(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[tokio::test]
async fn reset_password_cli() {
    let d = Dir::new();
    let pool = backend::connect(&d.url()).await.unwrap();
    backend::create_user(&pool, "-neo", "password123", false).await.unwrap();
    let o = d.reset("-neo");
    assert!(o.status.success(), "код {:?}", o.status.code());
    let out = String::from_utf8(o.stdout.clone()).unwrap();
    let password = out
        .lines()
        .find_map(|l| l.strip_prefix("Временный пароль для «-neo»: "))
        .expect("нет строки с паролем")
        .to_string();
    assert_eq!(password.len(), 14);
    assert!(out.lines().any(|l| l == "Все сеансы завершены. После входа смените пароль в настройках."));
    assert_eq!(all(&o).matches(&password).count(), 1, "пароль — один раз, в журнале его нет");
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE name = '-neo'").fetch_one(&pool).await.unwrap();
    assert!(backend::security::verify_password(&password, Some(&hash)));
    pool.close().await;
}

#[tokio::test]
async fn reset_password_cli_unknown() {
    let d = Dir::new();
    let pool = backend::connect(&d.url()).await.unwrap();
    let o = d.reset("nobody");
    assert!(!o.status.success());
    assert!(!all(&o).contains("Временный пароль"));
    assert!(String::from_utf8_lossy(&o.stderr).contains("nobody"), "в ошибке есть ник: {}", String::from_utf8_lossy(&o.stderr));
    pool.close().await;
}

#[test]
fn reset_password_cli_no_db() {
    let d = Dir::new();
    let o = d.reset("neo");
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("база не найдена"), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!d.db().exists(), "пустая база не создаётся");
}

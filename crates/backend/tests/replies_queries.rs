//! Число запросов к базе при чтении истории. Один тест на файл: считаются все запросы процесса
//! (SQLite выполняет их в своём потоке, поэтому подписчик журнала — общий).

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};

use common::*;
use tracing_subscriber::{Layer, layer::Context, prelude::*};

static QUERIES: AtomicUsize = AtomicUsize::new(0);

struct Counter;

impl<S: tracing::Subscriber> Layer<S> for Counter {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() == "sqlx::query" {
            QUERIES.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn quotes_are_batched() {
    tracing_subscriber::registry().with(Counter).init();
    let s = stage().await;
    let mut cost = Vec::new();
    for n in [1, 50] {
        let ch = s.channel(&format!("канал {n}"), "text", None).await;
        let mut ids = Vec::new();
        for reply_to in (0..n).map(|_| None).chain((0..n).map(Some)) {
            let reply_to: Option<i64> = reply_to.map(|i: usize| ids[i]);
            let id: i64 = sqlx::query_scalar("INSERT INTO messages (channel_id, author_id, content, created_at, reply_to) VALUES (?, ?, 'x', 0, ?) RETURNING id")
                .bind(ch).bind(s.user.1).bind(reply_to)
                .fetch_one(&s.t.pool).await.unwrap();
            ids.push(id);
        }
        QUERIES.store(0, Ordering::SeqCst);
        let page = s.history(&s.owner.0, ch, &format!("?limit={n}")).await;
        // последний запрос пишется в журнал в потоке SQLite — чуть позже ответа
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        cost.push(QUERIES.load(Ordering::SeqCst));
        assert_eq!(page.iter().filter(|m| m.quote.is_some()).count(), n);
    }
    assert!(cost[0] > 0, "запросы не считаются");
    assert_eq!(cost[0], cost[1]);
}

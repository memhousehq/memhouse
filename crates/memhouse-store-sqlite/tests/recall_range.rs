// SPDX-License-Identifier: Apache-2.0
//! `occurred_from` and `occurred_to` on a recall: a filter on the event time, inside the statement.

use chrono::{DateTime, Utc};
use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::types::*;
use memhouse_core::{Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use std::sync::Arc;

fn at(day: &str) -> Option<DateTime<Utc>> {
    Some(format!("{day}T00:00:00Z").parse().unwrap())
}

async fn engine(dir: &std::path::Path) -> Engine {
    let store = SqliteStore::open(&dir.join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(8));
    store.migrate(8, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = 8;
    Engine::new(Arc::new(store), embedder, None, cfg)
}

#[tokio::test]
async fn a_range_keeps_only_what_happened_inside_it() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    for (text, day) in [("Repotted the fern in the kitchen.", Some("2026-03-01")), ("Watered the fern on the balcony.", Some("2026-03-10")), ("A fern likes shade.", None)] {
        let r =
            e.remember(RememberRequest { content: text.into(), subject: Some("user:ada".into()), occurred_at: day.and_then(at), wait: true, ..Default::default() }).await.unwrap();
        assert_eq!(r.status, MemoryStatus::Committed, "{text}: {:?}", r.note);
    }
    let ask = |from: Option<&str>, to: Option<&str>, mode| RecallRequest {
        subject: Some("user:ada".into()),
        query: "fern".into(),
        occurred_from: from.and_then(at),
        occurred_to: to.and_then(at),
        mode: Some(mode),
        ..Default::default()
    };
    for mode in [RetrievalMode::Hybrid, RetrievalMode::Keyword] {
        let found = |r: RecallResult| {
            let mut t: Vec<String> = r.hits.into_iter().map(|h| h.memory.content.split(' ').next().unwrap().to_string()).collect();
            t.sort();
            t.join(" ")
        };
        assert_eq!(found(e.recall(ask(None, None, mode)).await.unwrap()), "A Repotted Watered");
        // The start is inside the range, the end is not.
        assert_eq!(found(e.recall(ask(Some("2026-03-01"), Some("2026-03-10"), mode)).await.unwrap()), "Repotted");
        // One end alone is a range too. What was written without an event time has the time it
        // was written, which is after both.
        assert_eq!(found(e.recall(ask(Some("2026-03-02"), None, mode)).await.unwrap()), "A Watered");
        assert_eq!(found(e.recall(ask(None, Some("2026-03-11"), mode)).await.unwrap()), "Repotted Watered");
    }
    let refused = e.recall(ask(Some("2026-03-10"), Some("2026-03-01"), RetrievalMode::Hybrid)).await.unwrap_err();
    assert!(format!("{refused:#}").contains("occurred_from must be before occurred_to"), "{refused:#}");
}

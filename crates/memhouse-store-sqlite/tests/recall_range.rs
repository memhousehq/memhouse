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
    // Between two microseconds, a bound means the later one: an event at the first is before such an
    // end and before such a start.
    let just_after = "2026-03-01T00:00:00.0000005Z".parse().ok();
    let found = |r: RecallResult| r.hits.iter().filter(|h| h.memory.content.starts_with("Repotted")).count();
    for mode in [RetrievalMode::Hybrid, RetrievalMode::Keyword] {
        let before = RecallRequest { occurred_to: just_after, ..ask(Some("2026-03-01"), None, mode) };
        let after = RecallRequest { occurred_from: just_after, ..ask(None, None, mode) };
        assert_eq!((found(e.recall(before).await.unwrap()), found(e.recall(after).await.unwrap())), (1, 0));
    }
    // A range without an end has none, and an end at the last time there is is no overflow.
    let ends = [
        ("The fern outlives the calendar.", "9999-12-31T23:59:59.5Z".parse().ok()),
        ("The very last fern withers.", "9999-12-31T23:59:59.999999Z".parse().ok()),
        // Before the first time Postgres can hold; SQLite holds it.
        ("The first fern unrolls.", DateTime::from_timestamp(-210_866_803_201, 0)),
    ];
    for (content, occurred_at) in ends {
        assert!(occurred_at.is_some());
        e.remember(RememberRequest { content: content.into(), subject: Some("user:ada".into()), occurred_at, wait: true, ..Default::default() }).await.unwrap();
    }
    for to in [None, Some(DateTime::<Utc>::MAX_UTC)] {
        let r = e.recall(RecallRequest { occurred_to: to, ..ask(Some("2026-03-02"), None, RetrievalMode::Hybrid) }).await.unwrap();
        for (content, _) in &ends[..2] {
            assert!(r.hits.iter().any(|h| h.memory.content == *content), "{content} {to:?}: {:?}", r.degraded);
        }
    }
    let r = e.recall(ask(None, Some("2026-03-02"), RetrievalMode::Hybrid)).await.unwrap();
    assert!(r.hits.iter().any(|h| h.memory.content == ends[2].0), "{:?}", r.degraded);
    let refused = e.recall(ask(Some("2026-03-10"), Some("2026-03-01"), RetrievalMode::Hybrid)).await.unwrap_err();
    assert!(format!("{refused:#}").contains("occurred_from must be before occurred_to"), "{refused:#}");
}

async fn put(e: &Engine, kind: MemoryKind, content: &str, day: &str, more: RememberRequest) -> uuid::Uuid {
    let r = e.remember(RememberRequest { content: content.into(), kind: Some(kind), subject: Some("user:ada".into()), occurred_at: at(day), wait: true, ..more }).await.unwrap();
    if r.status == MemoryStatus::Candidate && kind != MemoryKind::Commitment {
        let approve = ReviewRequest { id: r.id, action: ReviewAction::Commit, reason: None, content: None };
        e.caller(memhouse_core::identity::Identity::operator(&e.cfg, "dana")).review(approve).await.unwrap();
    }
    r.id
}

/// What a recall adds beside its search keeps to the range as well: a term the question names,
/// a preference that overrides a hit, a commitment that is still open.
#[tokio::test]
async fn nothing_a_recall_adds_is_outside_the_range() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let spec = memhouse_core::policy::parse_spec("name = \"t\"\n[scope]\ntenant = \"default\"\n[types.commitment]\nhold_until_fulfilled = true").unwrap();
    let v = e.policy_propose("default", &spec, "cli:ada", None).await.unwrap().version;
    e.policy_approve("default", v, "Dana").await.unwrap();
    let none = RememberRequest::default;
    let keyed = |scope| RememberRequest {
        structured: Some(Structured { record_type: "preference".into(), attrs: serde_json::json!({ "key": "drink", "value": "a drink" }) }),
        scope: Some(scope),
        ..none()
    };
    let term = put(&e, MemoryKind::Taxonomic, "ARR means annual recurring revenue.", "2026-03-10", none()).await;
    let org = put(&e, MemoryKind::Preference, "Coffee is the usual drink.", "2026-03-01", keyed(Scope { org: Some("acme".into()), ..Default::default() })).await;
    let user = put(&e, MemoryKind::Preference, "Green tea is the usual drink.", "2026-03-10", keyed(Scope { user: Some("ada".into()), ..Default::default() })).await;
    let promise = put(&e, MemoryKind::Commitment, "We will send the invoice.", "2026-03-10", none()).await;
    let found = |q: &str, to: Option<&str>| {
        let r = RecallRequest {
            subject: Some("user:ada".into()),
            query: q.into(),
            occurred_to: to.and_then(at),
            scope: Some(Scope { org: Some("acme".into()), user: Some("ada".into()), ..Default::default() }),
            ..Default::default()
        };
        let e = &e;
        async move { e.recall(r).await.unwrap().hits.iter().map(|h| h.memory.id).collect::<Vec<_>>() }
    };
    let all = found("What is ARR, and what is the usual drink?", None).await;
    assert!(all.contains(&term) && all.contains(&user) && all.contains(&promise) && !all.contains(&org), "{all:?}");
    // The narrower preference still decides: the broader one is not what applied, and is not shown.
    let early = found("What is ARR, and what is the usual drink?", Some("2026-03-02")).await;
    assert!(early.is_empty(), "{early:?}");
}

/// Newer notes outside the range do not hide an older one inside it.
#[tokio::test]
async fn an_old_working_note_inside_the_range_is_found() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let session = || Scope { session: Some("s1".into()), ..Default::default() };
    let note = |i: usize, day| {
        let e = &e;
        async move { put(e, MemoryKind::Working, &format!("Note number {i} about task {i}."), day, RememberRequest { scope: Some(session()), ..Default::default() }).await }
    };
    let first = note(0, "2026-03-01").await;
    for i in 1..=50 {
        note(i, "2026-03-10").await;
    }
    let r = RecallRequest {
        subject: Some("user:ada".into()),
        query: "note".into(),
        k: Some(1),
        kinds: Some(vec![MemoryKind::Working]),
        scope: Some(session()),
        occurred_to: at("2026-03-02"),
        ..Default::default()
    };
    let hits = e.recall(r).await.unwrap().hits;
    assert_eq!(hits.iter().map(|h| h.memory.id).collect::<Vec<_>>(), [first]);
}

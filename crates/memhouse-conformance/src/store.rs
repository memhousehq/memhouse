// SPDX-License-Identifier: Apache-2.0
//! The store kit (DEP-02): what the engine relies on a store for. Most checks drive the real
//! engine over the store under test, with a deterministic embedder and extractor, so they
//! test the store the way it is used; a few call the interface directly.

use crate::fakes::{EchoExtractor, HashEmbedder};
use crate::{unless, Report};
use chrono::{DateTime, Utc};
use memhouse_core::config::Config;
use memhouse_core::enrich::Spend;
use memhouse_core::traits::Store;
use memhouse_core::types::*;
use memhouse_core::Engine;
use std::sync::Arc;
use uuid::Uuid;

/// Vector size the kit migrates the store to.
pub const DIM: usize = 64;

async fn remember(e: &Engine, subject: &str, content: &str) -> anyhow::Result<RememberResult> {
    e.remember(RememberRequest {
        subject: Some(subject.into()),
        content: content.into(),
        actor: Some("conformance".into()),
        source: Some("conformance".into()),
        wait: true,
        ..Default::default()
    })
    .await
}

async fn recall(e: &Engine, subject: &str, query: &str, mode: RetrievalMode, candidates: bool) -> anyhow::Result<Vec<Hit>> {
    let r = e
        .recall(RecallRequest {
            subject: Some(subject.into()),
            query: query.into(),
            k: Some(10),
            mode: Some(mode),
            analyze: Some(false),
            include_candidates: candidates,
            actor: Some("conformance".into()),
            ..Default::default()
        })
        .await?;
    anyhow::ensure!(r.degraded.is_none(), "the recall was degraded: {:?}", r.degraded);
    Ok(r.hits)
}

fn contents(hits: &[Hit]) -> Vec<&str> {
    hits.iter().map(|h| h.memory.content.as_str()).collect()
}

async fn store_status(store: &dyn Store, tenant: &str, id: Uuid) -> anyhow::Result<Option<MemoryStatus>> {
    Ok(store.get(tenant, id).await?.map(|m| m.status))
}

/// The store contract. Give the kit a **fresh, empty store** (a test database): it migrates it
/// for a 64-dimension stand-in embedder and writes into tenants of its own.
/// ACC-01: see the check `relationships_decide_alike`.
async fn relationships(store: &Arc<dyn Store>, tenant: &str) -> anyhow::Result<Option<String>> {
    use memhouse_core::relations::{evaluate, Ask, Relations, Relationship, RelationshipFilter, Right, MAX_MEMBERSHIPS, MEMBER};
    let tenant = format!("{tenant}-relationships");
    let t0 = chrono::DateTime::from_timestamp(1_780_000_000, 0).unwrap_or_default();
    let hours = |h: u64| t0 + chrono::Duration::hours(h as i64);
    let audit = |action: &str| memhouse_core::intake::AuditEntry { actor: "kit".into(), action: action.into(), subject: None, memory_id: None, detail: serde_json::json!({}) };
    let tuple = |tenant: &str, source: String, relation: &str, object: String| Relationship {
        id: Uuid::now_v7(),
        tenant: tenant.into(),
        source,
        relation: relation.into(),
        object,
        valid_from: t0,
        valid_to: None,
        purpose: None,
        consent: None,
        created_by: "kit".into(),
        created_at: t0,
        ended_at: None,
        changed: 0,
    };
    // Fixed cases that look like chance: every run is the same.
    let mut state = 27u64;
    let mut pick = |n: u64| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) % n
    };
    let mut all = vec![];
    for n in 0..90u64 {
        let source = if pick(2) == 0 { format!("user:{}", pick(6)) } else { format!("team:{}", pick(8)) };
        let mut r = if pick(3) > 0 {
            tuple(&tenant, source, MEMBER, format!("team:{}", pick(8)))
        } else {
            tuple(&tenant, source, ["treats", "reviews"][pick(2) as usize], format!("kit:{}", pick(4)))
        };
        r.valid_from = hours(pick(4));
        r.valid_to = (pick(2) == 0).then(|| r.valid_from + chrono::Duration::hours(1 + pick(5) as i64));
        r.purpose = (pick(4) == 0).then(|| "referral".to_string());
        r.consent = (n % 9 == 0).then(|| "consent:1".to_string());
        all.push(r);
    }
    // A chain as long as one may be, and one that is a membership longer.
    for (who, length) in [("user:far", MAX_MEMBERSHIPS), ("user:too-far", MAX_MEMBERSHIPS + 1)] {
        let mut at = who.to_string();
        for n in 1..=length {
            let group = format!("{who}/{n}");
            all.push(tuple(&tenant, at, MEMBER, group.clone()));
            at = group;
        }
        all.push(tuple(&tenant, at, "treats", "kit:0".into()));
    }
    let mut puts = vec![];
    for r in &all {
        let (store, r, audit) = (store.clone(), r.clone(), audit("relationship.create"));
        puts.push(tokio::spawn(async move { store.relationship_put(&r, &audit).await }));
    }
    let mut numbers = vec![];
    for (r, p) in all.iter_mut().zip(puts) {
        r.changed = p.await??;
        numbers.push(r.changed);
    }
    numbers.sort_unstable();
    let numbered = numbers.iter().copied().eq(1..=all.len() as u64) && store.relationships_changed(&tenant).await? == all.len() as u64;
    let other = tuple(&format!("{tenant}-other"), "user:stranger".into(), "treats", "kit:0".into());
    let others_first = store.relationship_put(&other, &audit("relationship.create")).await?;

    let relations = Relations([("treats".to_string(), Right::Write), ("reviews".to_string(), Right::Read)].into());
    let (mut wrong, mut allowed, mut asked) = (vec![], 0, 0);
    let who: Vec<String> = (0..6).map(|n| format!("user:{n}")).chain(["user:far", "user:too-far", "user:stranger"].map(String::from)).collect();
    for round in 0..2 {
        for principal in &who {
            for subject in (0..4).map(|n| format!("kit:{n}")) {
                for at in (0..10).step_by(3).map(hours) {
                    let found = store.relationships_reaching(&tenant, principal, &subject, at).await?;
                    for (right, purpose) in [(Right::Read, None), (Right::Write, None), (Right::Read, Some("referral"))] {
                        let ask = Ask { tenant: &tenant, principal, subject: &subject, right, purpose, at };
                        let (got, expected) = (evaluate(&found, &relations, &ask), evaluate(&all, &relations, &ask));
                        asked += 1;
                        allowed += usize::from(expected.is_some());
                        if got != expected {
                            wrong.push(format!("round {round}: {ask:?}: {got:?}, not {expected:?}"));
                        }
                    }
                }
            }
        }
        if round == 0 {
            // The withdrawal of a consent: every relationship that names it, as one change.
            let withdrawn = RelationshipFilter { consent: Some("consent:1".into()), ..Default::default() };
            let before = all.len() as u64;
            let (one, two) =
                (store.relationships_end(&tenant, &withdrawn, &audit("relationship.end")).await?, store.relationships_end(&tenant, &withdrawn, &audit("relationship.end")).await?);
            if (one.ended, one.changed, two.ended, two.changed) != (10, before + 1, 0, before + 1) {
                wrong.push(format!("the consent's end: {one:?}, then {two:?}"));
            }
            for r in all.iter_mut().filter(|r| r.consent.is_some()) {
                r.ended_at = Some(t0);
            }
        }
    }
    let active = store.relationships(&tenant, &Default::default(), false, None, 1000).await?;
    let every = store.relationships(&tenant, &Default::default(), true, None, 1000).await?;
    let page = store.relationships(&tenant, &Default::default(), true, every.get(4).map(|r| r.id), 5).await?;
    let listed = every.len() == all.len()
        && active.len() == all.len() - 10
        && active.iter().all(|r| r.ended_at.is_none())
        && every.windows(2).all(|w| w[0].id > w[1].id)
        && page == every[5..10]
        && every.iter().filter(|r| r.ended_at.is_some()).all(|r| r.changed == all.len() as u64 + 1);
    // An end changes these two fields and no other.
    let but_its_end = |r: &Relationship| Relationship { ended_at: None, changed: 0, ..r.clone() };
    let whole = every.iter().all(|r| all.iter().any(|a| if r.ended_at.is_some() { a.ended_at.is_some() && but_its_end(a) == but_its_end(r) } else { a == r }));
    let events = store.audit_log(&tenant, 1000).await?;
    let ends: Vec<_> = events.iter().filter(|e| e.action == "relationship.end").map(|e| (e.detail["ended"].as_u64(), e.detail["changed"].as_u64())).collect();
    let audited =
        events.iter().filter(|e| e.action == "relationship.create" && e.detail["changed"].is_u64()).count() == all.len() && ends == [(Some(10), Some(all.len() as u64 + 1))];
    let ok = wrong.is_empty() && numbered && others_first == 1 && listed && whole && audited && allowed * 20 > asked;
    wrong.truncate(3);
    Ok(unless(ok, || {
        format!(
            "{allowed} of {asked} allowed; numbered: {numbered}, the other tenant's first: {others_first}, listed: {listed}, as stored: {whole}, audited: {audited}; {}",
            wrong.join("; ")
        )
    }))
}

pub async fn run_store_kit(store: Arc<dyn Store>) -> Report {
    let embedder = Arc::new(HashEmbedder::new(DIM));
    let mut r = Report::new("store", "store under test");
    let migrated = async {
        store.migrate(DIM, &embedder.id).await?;
        store.migrate(DIM, &embedder.id).await
    }
    .await;
    r.check(
        "migrate_is_repeatable",
        "migrating an empty store, and migrating it again, succeeds",
        migrated.as_ref().err().map(|e| format!("the adapter returned an error: {e:#}")),
    );
    if migrated.is_err() {
        return r;
    }
    let tenant = format!("kit-{}", Uuid::new_v4().simple());
    let t = tenant.as_str();
    let mut cfg = Config::default();
    cfg.memory.tenant = tenant.clone();
    cfg.enrich.enabled = true;
    cfg.enrich.gather_tokens = 0;
    cfg.enrich.min_user_chars = 1;
    cfg.enrich.workers = 0;
    cfg.governance.audit_reads = false;
    let e = Engine::new(store.clone(), embedder.clone(), None, cfg.clone()).with_chat(Some(Arc::new(EchoExtractor)));
    let (a, b) = ("kit:store-a", "kit:store-b");

    let first = match remember(&e, a, "The warehouse in Tallinn has four loading docks.").await {
        Ok(w) => w,
        Err(err) => {
            r.check("write_reads_back", "a write is stored", Some(format!("the write failed: {err:#}")));
            return r;
        }
    };
    r.outcome(
        "write_reads_back",
        "a committed write reads back by id with its content, tenant, subject and kind",
        async {
            let m = store.get(t, first.id).await?;
            let ok = m.as_ref().is_some_and(|m| {
                m.content == "The warehouse in Tallinn has four loading docks."
                    && m.tenant == t
                    && m.subject == a
                    && m.kind == MemoryKind::Semantic
                    && m.status == MemoryStatus::Committed
            });
            Ok(unless(ok, || format!("read back: {:?}", m.map(|m| (m.status.as_str().to_string(), m.subject, m.content)))))
        }
        .await,
    );
    r.outcome(
        "exact_duplicate_is_not_stored_twice",
        "writing the same content again for the same subject returns the stored record and adds none",
        async {
            let again = remember(&e, a, "The warehouse in Tallinn has four loading docks.").await?;
            let n = store.list(&ListQuery { tenant: tenant.clone(), subject: Some(a.into()), include_inactive: true, limit: 100, ..Default::default() }).await?.len();
            Ok(unless(again.id == first.id && again.deduplicated && n == 1, || {
                format!("second write id equal: {}, deduplicated: {}, records: {n}", again.id == first.id, again.deduplicated)
            }))
        }
        .await,
    );
    r.outcome(
        "find_by_hash_prefers_the_live_record",
        "of several records with one content hash, the lookup by hash gives the committed one, else the candidate, else a rejected one unless the worker rejected it for a policy that changed, whatever order they were written and updated in",
        async {
            let hash = memhouse_core::engine::content_hash(&format!("kit-{}", Uuid::new_v4().simple()));
            let base = store.get(t, first.id).await?.ok_or_else(|| anyhow::anyhow!("the first record is gone"))?;
            let copy = |status: MemoryStatus, n: i64| {
                let mut m = base.clone();
                (m.id, m.status, m.subject) = (Uuid::now_v7(), status, "kit:same-hash".to_string());
                m.content = format!("The same statement, written again ({n}).");
                m.created_at += chrono::Duration::milliseconds(n);
                NewMemory::new(m, hash.clone())
            };
            // What the worker rejected for a policy that changed meanwhile, which its own audit
            // event says, answers nowhere: the engine writes such content again.
            let mark = |r: &mut NewMemory| r.memory.metadata = serde_json::json!({ (memhouse_core::intake::REJECTED_FOR): memhouse_core::intake::REJECTED_FOR_SIZE });
            let hashes = std::slice::from_ref(&hash);
            let mut long = copy(MemoryStatus::Rejected, -1);
            mark(&mut long);
            store.insert(std::slice::from_ref(&long)).await?;
            // An event that only quotes the field is not that event.
            store.audit("kit", "memory.reject", t, Some("kit:same-hash"), Some(long.memory.id), serde_json::json!({ "reason": "\"rejected_for\":\"x\"" })).await?;
            let marked = store.find_by_hash(t, "kit:same-hash", &hash).await? == Some(long.memory.id) && store.existing_hashes(t, "kit:same-hash", hashes).await?.contains(&hash);
            let detail = serde_json::json!({ (memhouse_core::intake::REJECTED_FOR): memhouse_core::intake::REJECTED_FOR_SIZE });
            store.audit("kit", "memory.reject", t, Some("kit:same-hash"), Some(long.memory.id), detail).await?;
            let gone = store.find_by_hash(t, "kit:same-hash", &hash).await?.is_none() && store.existing_hashes(t, "kit:same-hash", hashes).await?.is_empty();
            // A rejected repeat written first, then the candidate it repeats, then a later repeat.
            // The mark alone, as an import can bring it, does not make a record one of the above.
            let (mut early, held, late) = (copy(MemoryStatus::Rejected, 0), copy(MemoryStatus::Candidate, 1), copy(MemoryStatus::Rejected, 2));
            mark(&mut early);
            store.insert(std::slice::from_ref(&early)).await?;
            let judged = store.find_by_hash(t, "kit:same-hash", &hash).await? == Some(early.memory.id);
            store.insert(std::slice::from_ref(&held)).await?;
            store.insert(std::slice::from_ref(&late)).await?;
            let mut picks = vec![store.find_by_hash(t, "kit:same-hash", &hash).await?];
            // The candidate's row is rewritten several times (labels), which moves it in a
            // store that appends new row versions; the answer must stay the same.
            for i in 0..5 {
                store.set_labels(t, held.memory.id, &[format!("kit-{i}")]).await?;
                picks.push(store.find_by_hash(t, "kit:same-hash", &hash).await?);
            }
            let committed = copy(MemoryStatus::Committed, 3);
            store.insert(std::slice::from_ref(&committed)).await?;
            let now = store.find_by_hash(t, "kit:same-hash", &hash).await?;
            for id in [long.memory.id, early.memory.id, held.memory.id, late.memory.id, committed.memory.id] {
                store.delete(t, id, "conformance").await?;
            }
            Ok(unless(marked && gone && judged && picks.iter().all(|p| *p == Some(held.memory.id)) && now == Some(committed.memory.id), || {
                format!(
                    "with a candidate between two rejected repeats the lookup gave the candidate in {} of {} tries; with a committed record added it gave the committed one: {}; a record with only the mark of a changed policy was found: {marked}, one whose rejection says so was not: {gone}, nor hid another rejected one: {judged}",
                    picks.iter().filter(|p| **p == Some(held.memory.id)).count(),
                    picks.len(),
                    now == Some(committed.memory.id)
                )
            }))
        }
        .await,
    );
    r.outcome(
        "keyword_search_finds_by_word",
        "a keyword recall finds the record by a word it contains, and nothing for a word it does not",
        async {
            let (hit, miss) = (recall(&e, a, "loading docks", RetrievalMode::Keyword, false).await?, recall(&e, a, "zeppelin", RetrievalMode::Keyword, false).await?);
            Ok(unless(hit.iter().any(|h| h.memory.id == first.id) && miss.is_empty(), || {
                format!("for \"loading docks\": {:?}; for \"zeppelin\": {:?}", contents(&hit), contents(&miss))
            }))
        }
        .await,
    );
    r.outcome(
        "vector_search_ranks_by_similarity",
        "a vector recall returns the closest record first",
        async {
            let other = remember(&e, a, "Priya's favourite tea is a smoky lapsang.").await?;
            let hits = recall(&e, a, "how many loading docks does the Tallinn warehouse have", RetrievalMode::Dense, false).await?;
            Ok(unless(hits.first().map(|h| h.memory.id) == Some(first.id) && hits.iter().any(|h| h.memory.id == other.id), || format!("order: {:?}", contents(&hits))))
        }
        .await,
    );
    r.outcome(
        "subjects_are_isolated",
        "a recall for one subject never returns another subject's record",
        async {
            let hits = recall(&e, b, "loading docks Tallinn warehouse", RetrievalMode::Hybrid, true).await?;
            Ok(unless(hits.is_empty(), || format!("subject B's recall returned {:?}", contents(&hits))))
        }
        .await,
    );
    r.outcome(
        "tenants_are_isolated",
        "another tenant neither reads the record by id nor finds it by recall",
        async {
            let other = format!("{tenant}-other");
            let theirs = e
                .remember(RememberRequest {
                    tenant: Some(other.clone()),
                    subject: Some(a.into()),
                    content: "The other tenant's warehouse has nine loading docks.".into(),
                    actor: Some("conformance".into()),
                    wait: true,
                    ..Default::default()
                })
                .await?;
            let (by_id, cross) = (store.get(t, theirs.id).await?, store.get(&other, first.id).await?);
            let hits = recall(&e, a, "warehouse loading docks", RetrievalMode::Hybrid, true).await?;
            let leaked = hits.iter().any(|h| h.memory.id == theirs.id);
            e.forget_by(ForgetRequest { tenant: Some(other.clone()), all: true, confirm: Some(other), actor: Some("conformance".into()), ..Default::default() }).await?;
            Ok(unless(by_id.is_none() && cross.is_none() && !leaked, || format!("read across tenants by id: {}, {}; found by recall: {leaked}", by_id.is_some(), cross.is_some())))
        }
        .await,
    );
    r.outcome(
        "revision_keeps_the_old_version",
        "a revision becomes the current version; the old one stays, superseded and linked, and is not recalled",
        async {
            let new = e
                .revise(ReviseRequest {
                    id: first.id,
                    content: "The warehouse in Tallinn has six loading docks.".into(),
                    actor: Some("conformance".into()),
                    wait: true,
                    ..Default::default()
                })
                .await?;
            let (old, cur) = (store.get(t, first.id).await?, store.get(t, new.id).await?);
            let hits = recall(&e, a, "loading docks", RetrievalMode::Hybrid, false).await?;
            let ok = old.as_ref().is_some_and(|m| m.status == MemoryStatus::Superseded)
                && cur.as_ref().is_some_and(|m| m.status == MemoryStatus::Committed && m.supersedes == Some(first.id))
                && hits.iter().any(|h| h.memory.id == new.id)
                && !hits.iter().any(|h| h.memory.id == first.id);
            Ok(unless(ok, || {
                format!(
                    "old: {:?}, new: {:?}, recalled: {:?}",
                    old.map(|m| m.status.as_str().to_string()),
                    cur.map(|m| (m.status.as_str().to_string(), m.supersedes)),
                    contents(&hits)
                )
            }))
        }
        .await,
    );
    r.outcome(
        "held_candidates_are_hidden",
        "a held plan is stored as a candidate, left out of a recall, and returned only when candidates are asked for",
        async {
            let plan = remember(&e, a, "I plan to open a second warehouse in Riga next year.").await?;
            let (without, with) =
                (recall(&e, a, "second warehouse Riga", RetrievalMode::Hybrid, false).await?, recall(&e, a, "second warehouse Riga", RetrievalMode::Hybrid, true).await?);
            let ok = plan.status == MemoryStatus::Candidate && !without.iter().any(|h| h.memory.id == plan.id) && with.iter().any(|h| h.memory.id == plan.id);
            Ok(unless(ok, || {
                format!(
                    "status {}, in a plain recall: {}, with candidates: {}",
                    plan.status.as_str(),
                    without.iter().any(|h| h.memory.id == plan.id),
                    with.iter().any(|h| h.memory.id == plan.id)
                )
            }))
        }
        .await,
    );
    r.outcome(
        "denied_labels_are_filtered_in_the_store",
        "a list or a search with denied labels leaves out every record that carries one",
        async {
            let secret = e
                .remember(RememberRequest {
                    subject: Some(a.into()),
                    content: "The vault code rotates every Monday.".into(),
                    labels: vec!["kit-secret".into()],
                    actor: Some("conformance".into()),
                    wait: true,
                    ..Default::default()
                })
                .await?;
            let listed =
                store.list(&ListQuery { tenant: tenant.clone(), subject: Some(a.into()), limit: 100, denied_labels: vec!["kit-secret".into()], ..Default::default() }).await?;
            let all = store.list(&ListQuery { tenant: tenant.clone(), subject: Some(a.into()), limit: 100, ..Default::default() }).await?;
            Ok(unless(!listed.iter().any(|m| m.id == secret.id) && all.iter().any(|m| m.id == secret.id), || {
                format!("with the label denied the record was listed: {}; without: {}", listed.iter().any(|m| m.id == secret.id), all.iter().any(|m| m.id == secret.id))
            }))
        }
        .await,
    );

    r.outcome(
        "list_by_event_time",
        "a list of an event-time range holds what happened from its start to before its end, chosen before the limit",
        async {
            let subject = "kit:store-when";
            let day = |d: u32| chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 3, d, 0, 0, 0).unwrap();
            let mut ids = vec![];
            for (d, content) in [(1, "The first crane was tested."), (5, "A forklift broke down."), (10, "Two lorries left for Riga.")] {
                let made = e
                    .remember(RememberRequest {
                        subject: Some(subject.into()),
                        content: content.into(),
                        occurred_at: Some(day(d)),
                        actor: Some("conformance".into()),
                        wait: true,
                        ..Default::default()
                    })
                    .await?;
                ids.push(made.id);
            }
            let within = |a: DateTime<Utc>, b: DateTime<Utc>| {
                let q = ListQuery { tenant: tenant.clone(), subject: Some(subject.into()), limit: 1, occurred: Some((a, b)), ..Default::default() };
                let store = &store;
                async move { anyhow::Ok(store.list(&q).await?.iter().map(|m| m.id).collect::<Vec<_>>()) }
            };
            // An open end is the first or the last time there is, whatever the store can hold.
            let (first, last) = (DateTime::<Utc>::MIN_UTC, DateTime::<Utc>::MAX_UTC);
            // An end before all that is no error either.
            let before = DateTime::from_timestamp(-210_866_803_201, 0).unwrap_or(first);
            let got = [
                within(day(1), day(5)).await?,
                within(day(5), day(10)).await?,
                within(day(2), day(5)).await?,
                within(first, day(5)).await?,
                within(day(5), last).await?,
                within(first, before).await?,
            ];
            Ok(unless(got == [vec![ids[0]], vec![ids[1]], vec![], vec![ids[0]], vec![ids[2]], vec![]], || format!("written {ids:?}, the ranges gave {got:?}")))
        }
        .await,
    );

    // Derived data: facts extracted from a round go when the round goes.
    let spend = Spend::default();
    let derived = |subject: &'static str| {
        let (e, tenant) = (e.clone(), tenant.clone());
        async move {
            anyhow::Ok(
                e.list(Some(tenant), Some(subject.to_string()), None, 1000, 0, true)
                    .await?
                    .into_iter()
                    .filter(|m| m.metadata["derived"].as_bool() == Some(true))
                    .collect::<Vec<_>>(),
            )
        }
    };
    let ingest = |subject: &'static str, session: &'static str, text: &'static str| {
        let e = e.clone();
        async move {
            e.ingest(IngestRequest {
                subject: Some(subject.into()),
                session_id: Some(session.into()),
                messages: vec![Message { role: "user".into(), content: text.into(), timestamp: None, id: Some(format!("{session}-m1")) }],
                actor: Some("conformance".into()),
                wait: true,
                ..Default::default()
            })
            .await
        }
    };
    r.outcome(
        "delete_cascades_to_derived_facts",
        "deleting a conversation round also deletes the facts extracted from it",
        async {
            let ing = ingest(b, "s1", "We adopted a kitten called Marzipan last weekend.").await?;
            for _ in 0..200 {
                let st = store.enrich_status(t, Some(b)).await?;
                if st.pending + st.running == 0 {
                    break;
                }
                e.enrich_once_for(t, b, &spend).await?;
            }
            let before = derived(b).await?;
            anyhow::ensure!(
                before.iter().any(|m| m.content.contains("Marzipan")),
                "the kit could not set up the check: no fact was extracted from the round ({} derived records)",
                before.len()
            );
            for id in &ing.ids {
                e.forget(None, *id, Some("conformance".into())).await?;
            }
            let after = derived(b).await?;
            let hits = recall(&e, b, "kitten Marzipan", RetrievalMode::Hybrid, true).await?;
            Ok(unless(after.is_empty() && hits.is_empty(), || {
                format!(
                    "after the round was deleted, {} fact(s) extracted from it are still stored ({:?}) and a recall returns {} hit(s)",
                    after.len(),
                    after.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
                    hits.len()
                )
            }))
        }
        .await,
    );
    r.outcome(
        "erasure_removes_everything",
        "erasing a subject removes its records, derived facts and queued extraction jobs; other subjects are untouched",
        async {
            ingest(b, "s2", "Our second kitten is called Nougat.").await?;
            remember(&e, b, "The cats are fed at seven every morning.").await?;
            e.forget_subject(None, b, Some("conformance".into())).await?;
            let left = e.list(Some(tenant.clone()), Some(b.to_string()), None, 1000, 0, true).await?;
            let jobs = store.enrich_status(t, Some(b)).await?;
            let kept = store.list(&ListQuery { tenant: tenant.clone(), subject: Some(a.into()), limit: 100, ..Default::default() }).await?.len();
            Ok(unless(left.is_empty() && jobs.pending + jobs.running + jobs.done + jobs.failed == 0 && kept >= 2, || {
                format!("{} records left, {} extraction jobs left, subject A has {kept} records", left.len(), jobs.pending + jobs.running + jobs.done + jobs.failed)
            }))
        }
        .await,
    );
    r.outcome(
        "audit_chain_is_intact",
        "every change wrote an audit event, and the hash chain verifies",
        async {
            let (n, broken) = store.audit_verify().await?;
            let log = store.audit_log(t, 500).await?;
            let has = |action: &str| log.iter().any(|a| a.action == action);
            // One action's events, newest first, and no more than asked for.
            let ids = |l: &[memhouse_core::types::AuditEvent]| l.iter().filter(|a| a.action == "memory.write").map(|a| a.id).collect::<Vec<_>>();
            let (writes, two) = (ids(&log), store.audit_of_action(t, "memory.write", None, 2).await?);
            // The next page is what is older than the last event of this one.
            let next = match two.last() {
                Some(last) => ids(&store.audit_of_action(t, "memory.write", Some(last.id), 2).await?),
                None => vec![],
            };
            let by_action = two.len() == writes.len().min(2)
                && ids(&two) == writes[..two.len()]
                && next == writes[two.len()..writes.len().min(two.len() + 2)]
                && store.audit_of_action("kit-someone-else", "memory.write", None, 2).await?.is_empty();
            Ok(unless(
                broken.is_none()
                    && by_action
                    && n > 0
                    && has("memory.write")
                    && has("memory.supersede")
                    && log.iter().any(|a| a.action.starts_with("memory.forget") || a.action.starts_with("memory.delete") || a.action.starts_with("subject.")),
                || {
                    let mut actions: Vec<&str> = log.iter().map(|a| a.action.as_str()).collect();
                    actions.sort();
                    actions.dedup();
                    format!("{n} events, chain broken at {broken:?}, actions recorded: {actions:?}")
                },
            ))
        }
        .await,
    );
    r.outcome(
        "embedding_cache_round_trip",
        "cached vectors come back by model and hash, and not for another model",
        async {
            let key = format!("kit-{}", Uuid::new_v4().simple());
            let v: Vec<f32> = (0..DIM).map(|i| i as f32 / DIM as f32).collect();
            store.embed_cache_put(&embedder.id, &[(key.clone(), v.clone())]).await?;
            let got = store.embed_cache_get(&embedder.id, std::slice::from_ref(&key)).await?;
            let other = store.embed_cache_get("another-model", std::slice::from_ref(&key)).await?;
            let same = got.first().is_some_and(|(k, g)| *k == key && g.len() == DIM && g.iter().zip(&v).all(|(x, y)| (x - y).abs() < 0.01));
            Ok(unless(same && other.is_empty(), || format!("{} vector(s) back for the model, {} for another model", got.len(), other.len())))
        }
        .await,
    );
    r.outcome(
        "idempotency_keys_round_trip",
        "a stored request key gives back its request hash and response, in its tenant only",
        async {
            let key = format!("kit-{}", Uuid::new_v4().simple());
            let response = serde_json::json!({ "id": "kit" });
            store.request_put(t, &key, a, "remember", "hash-1", &response).await?;
            let (mine, theirs) = (store.request_get(t, &key).await?, store.request_get("kit-someone-else", &key).await?);
            Ok(unless(mine.as_ref().is_some_and(|(h, v)| h == "hash-1" && *v == response) && theirs.is_none(), || {
                format!("read back: {mine:?}; another tenant: {}", theirs.is_some())
            }))
        }
        .await,
    );
    // Git-aware staleness (TR-TPL-02): the store applies `staleness::plan` to the references at
    // the observed paths, keeps the record's `stale_since` in step, and filters on it.
    let repo = "repo:kit";
    let linked = |content: &'static str, refs: Vec<CodeRef>| {
        let e = &e;
        async move {
            let written = e
                .remember(RememberRequest {
                    subject: Some(repo.into()),
                    content: content.into(),
                    code_refs: refs,
                    actor: Some("conformance".into()),
                    source: Some("conformance".into()),
                    wait: true,
                    ..Default::default()
                })
                .await?;
            anyhow::ensure!(written.status == MemoryStatus::Committed, "the write was not committed: {}", written.status.as_str());
            Ok::<Uuid, anyhow::Error>(written.id)
        }
    };
    let at = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap_or_default();
    let stale_of = |id: Uuid| {
        let store = &store;
        async move { Ok::<_, anyhow::Error>(store.get(t, id).await?.and_then(|m| m.stale_since)) }
    };
    r.outcome(
        "code_refs_observe_marks_staleness",
        "a file seen with another hash, deleted, or renamed with other content makes the references to it stale, and their records with them; the stored hash seen again clears it; a rename moves the reference; nothing else changes; a revision is stored with its references judged against its predecessor's as they are then",
        async {
            let parser = linked("The parser keeps its token table in a perfect hash.", vec![CodeRef::new("src/parse.rs", "p1"), CodeRef::new("src/lex.rs", "l1")]).await?;
            let lexer = linked("The lexer never allocates on the hot path.", vec![CodeRef::new("src/lex.rs", "l1")]).await?;
            let other = linked("The printer wraps lines at one hundred columns.", vec![CodeRef::new("src/print.rs", "x1")]).await?;
            let flagged = store.code_refs_observe(t, repo, &[FileState::present("src/parse.rs", "p2"), FileState::present("src/lex.rs", "l1")], at, &memhouse_core::traits::no_audit).await?;
            let one = flagged.len() == 1 && flagged[0].id == parser && flagged[0].path == "src/parse.rs" && flagged[0].flagged && flagged[0].stale;
            let since = (stale_of(parser).await?, stale_of(lexer).await?, stale_of(other).await?);
            // Another tenant and another subject see nothing of it, and change nothing.
            let elsewhere = store.code_refs_observe("kit-someone-else", repo, &[FileState::present("src/lex.rs", "l9")], at, &memhouse_core::traits::no_audit).await?.len()
                + store.code_refs_observe(t, "repo:kit-other", &[FileState::present("src/lex.rs", "l9")], at, &memhouse_core::traits::no_audit).await?.len();
            let again = store.code_refs_observe(t, repo, &[FileState::present("src/parse.rs", "p3")], at + chrono::Duration::hours(1), &memhouse_core::traits::no_audit).await?;
            let seen = store.representations(t, parser).await?.1.into_iter().find(|c| c.path == "src/parse.rs");
            let cleared = store.code_refs_observe(t, repo, &[FileState::present("src/parse.rs", "p1")], at, &memhouse_core::traits::no_audit).await?;
            let fresh = stale_of(parser).await?.is_none() && cleared.len() == 1 && cleared[0].cleared && !cleared[0].stale;
            // A rename with the same content moves the reference; with other content it is stale
            // too; a deletion is stale with no hash seen.
            let moved = store.code_refs_observe(t, repo, &[FileState::renamed("src/lex.rs", "src/scan.rs", "l1"), FileState::deleted("src/print.rs")], at, &memhouse_core::traits::no_audit).await?;
            let paths = |id: Uuid| {
                let store = &store;
                async move { Ok::<_, anyhow::Error>(store.representations(t, id).await?.1.into_iter().map(|c| (c.path, c.stale_since.is_some(), c.seen_hash)).collect::<Vec<_>>()) }
            };
            let (lexer_refs, other_refs) = (paths(lexer).await?, paths(other).await?);
            let renamed = lexer_refs == vec![("src/scan.rs".to_string(), false, None)] && stale_of(lexer).await?.is_none() && moved.iter().filter(|c| c.moved_from.as_deref() == Some("src/lex.rs")).count() == 2;
            let deleted = other_refs == vec![("src/print.rs".to_string(), true, None)] && stale_of(other).await? == Some(at);
            // A record that is stale already is reported as such when another of its files
            // changes: it did not become stale with that observation.
            let two = linked("The cache and the index are rebuilt together.", vec![CodeRef::new("src/cache.rs", "c1"), CodeRef::new("src/index.rs", "i1")]).await?;
            let one_file = store.code_refs_observe(t, repo, &[FileState::present("src/cache.rs", "c2")], at, &memhouse_core::traits::no_audit).await?;
            let other_file = store.code_refs_observe(t, repo, &[FileState::present("src/index.rs", "i2")], at, &memhouse_core::traits::no_audit).await?;
            let transitions = one_file.len() == 1 && one_file[0].id == two && !one_file[0].was_stale && one_file[0].stale && other_file.len() == 1 && other_file[0].flagged && other_file[0].was_stale;
            // Renames that pass through each other's paths in one batch: `b` to `c`, then `a`
            // to `b`, on a record that references both. And the events given for the changes
            // are in the audit log with them.
            let chain = linked("The reader and the writer share one buffer type.", vec![CodeRef::new("src/a.rs", "a1"), CodeRef::new("src/b.rs", "b1")]).await?;
            let event = |changes: &[RefChange]| {
                vec![memhouse_core::intake::AuditEntry {
                    actor: "conformance".into(),
                    action: "kit.observed".into(),
                    subject: Some(repo.to_string()),
                    memory_id: changes.first().map(|c| c.id),
                    detail: serde_json::json!({ "changes": changes.len() }),
                }]
            };
            let renamed_chain =
                store.code_refs_observe(t, repo, &[FileState::renamed("src/b.rs", "src/c.rs", "b1"), FileState::renamed("src/a.rs", "src/b.rs", "a1")], at, &event).await;
            let chain_refs: Vec<(String, String)> = store.representations(t, chain).await?.1.into_iter().map(|c| (c.path, c.blob_hash)).collect();
            let chained = renamed_chain.as_ref().is_ok_and(|c| c.len() == 2) && chain_refs == vec![("src/b.rs".to_string(), "a1".to_string()), ("src/c.rs".to_string(), "b1".to_string())];
            let audited = store.audit_log(t, 50).await?.iter().any(|e| e.action == "kit.observed" && e.memory_id == Some(chain) && e.detail["changes"] == 2);
            // A rename onto a path the record already references drops the old reference. If
            // that one was stale, the record is fresh again, and the change says so.
            let merge = linked("The codec tables are generated at build time.", vec![CodeRef::new("src/m1.rs", "x1"), CodeRef::new("src/m2.rs", "y1")]).await?;
            store.code_refs_observe(t, repo, &[FileState::present("src/m1.rs", "x2")], at, &memhouse_core::traits::no_audit).await?;
            let dropped = store.code_refs_observe(t, repo, &[FileState::renamed("src/m1.rs", "src/m2.rs", "y1")], at, &memhouse_core::traits::no_audit).await?;
            let merge_refs: Vec<(String, String)> = store.representations(t, merge).await?.1.into_iter().map(|c| (c.path, c.blob_hash)).collect();
            let merged = dropped.len() == 1
                && dropped[0].cleared
                && dropped[0].was_stale
                && !dropped[0].stale
                && dropped[0].moved_from.as_deref() == Some("src/m1.rs")
                && merge_refs == vec![("src/m2.rs".to_string(), "y1".to_string())]
                && stale_of(merge).await?.is_none();
            // A revision is stored with its references judged against its predecessor's as
            // they are when it is stored, whatever was read when the revision was made: here
            // the files are seen between that read and the insert.
            let revision = |old: Uuid, refs: Vec<CodeRef>, inherited: bool| {
                let store = &store;
                async move {
                    let mut m = store.get(t, old).await?.ok_or_else(|| anyhow::anyhow!("the record to revise is not stored"))?;
                    (m.id, m.supersedes) = (Uuid::now_v7(), Some(old));
                    m.content = format!("{} (revised)", m.content);
                    let mut n = NewMemory::new(m.clone(), memhouse_core::engine::content_hash(&m.content));
                    (n.code_refs, n.refs_inherited) = (refs, inherited);
                    let write = memhouse_core::intake::IntakeWrite { tenant: t.to_string(), records: vec![n], supersede: vec![(old, m.id)], ..Default::default() };
                    anyhow::ensure!(store.apply_intake(&write).await?, "the revision was not written");
                    let refs: Vec<(String, String, bool, Option<String>)> =
                        store.representations(t, m.id).await?.1.into_iter().map(|c| (c.path, c.blob_hash, c.stale_since.is_some(), c.seen_hash)).collect();
                    Ok::<_, anyhow::Error>((refs, stale_of(m.id).await?.is_some()))
                }
            };
            let own = linked("The session store evicts by last use.", vec![CodeRef::new("src/s1.rs", "s1")]).await?;
            store.code_refs_observe(t, repo, &[FileState::present("src/s1.rs", "s2")], at, &memhouse_core::traits::no_audit).await?;
            let own_after = revision(own, vec![CodeRef::new("src/s1.rs", "s1")], false).await?;
            let taken = linked("The upload path streams to disk in chunks.", vec![CodeRef::new("src/u1.rs", "u1"), CodeRef::new("src/u2.rs", "v1")]).await?;
            store.code_refs_observe(t, repo, &[FileState::present("src/u1.rs", "u2")], at, &memhouse_core::traits::no_audit).await?;
            // Read here by the reviser: `u1.rs` as last seen, `u2.rs`. Then the first is seen
            // restored and the second renamed.
            store.code_refs_observe(t, repo, &[FileState::present("src/u1.rs", "u1"), FileState::renamed("src/u2.rs", "src/u3.rs", "v1")], at, &memhouse_core::traits::no_audit).await?;
            let taken_after = revision(taken, vec![CodeRef::new("src/u1.rs", "u2"), CodeRef::new("src/u2.rs", "v1")], true).await?;
            let vanished = linked("The report generator caches its templates.", vec![CodeRef::new("src/r1.rs", "q1"), CodeRef::new("src/r3.rs", "q3")]).await?;
            // Two files, each renamed and then deleted, the second first. Nothing tells which
            // deleted file was which: each reference stays at the path and with the hash the
            // reviser read for it, stale, and none appears at a path that was not read.
            store
                .code_refs_observe(
                    t,
                    repo,
                    &[
                        FileState::renamed("src/r3.rs", "src/r4.rs", "q3"),
                        FileState::deleted("src/r4.rs"),
                        FileState::renamed("src/r1.rs", "src/r2.rs", "q1"),
                        FileState::deleted("src/r2.rs"),
                    ],
                    at,
                    &memhouse_core::traits::no_audit,
                )
                .await?;
            let vanished_after = revision(vanished, vec![CodeRef::new("src/r1.rs", "q1"), CodeRef::new("src/r3.rs", "q3")], true).await?;
            // A record that takes another's place without revising it (a reviewer's rewording)
            // is stored with that record's references as they are when it is inserted: a
            // report that arrives after the reviewer read them is not lost, and no other
            // record's state is touched.
            let reviewed = linked("The importer reads one batch at a time.", vec![CodeRef::new("src/i1.rs", "i1")]).await?;
            let sibling = linked("The importer's batch size is set in its header.", vec![CodeRef::new("src/i1.rs", "i2")]).await?;
            store.code_refs_observe(t, repo, &[FileState::present("src/i1.rs", "i2")], at, &memhouse_core::traits::no_audit).await?;
            // Read here by the reviewer (stale, seen `i2`). Then the file is seen again, changed.
            store.code_refs_observe(t, repo, &[FileState::present("src/i1.rs", "i3")], at, &memhouse_core::traits::no_audit).await?;
            let marks = |id: Uuid| {
                let store = &store;
                async move {
                    Ok::<_, anyhow::Error>(store.representations(t, id).await?.1.into_iter().map(|c| (c.path, c.blob_hash, c.stale_since.is_some(), c.seen_hash)).collect::<Vec<_>>())
                }
            };
            let sibling_before = marks(sibling).await?;
            let mut m = store.get(t, reviewed).await?.ok_or_else(|| anyhow::anyhow!("the reviewed record is not stored"))?;
            m.id = Uuid::now_v7();
            m.content = "The importer takes its input batch by batch.".into();
            let mut n = NewMemory::new(m.clone(), memhouse_core::engine::content_hash(&m.content));
            n.refs_from = Some(reviewed);
            anyhow::ensure!(store.apply_intake(&memhouse_core::intake::IntakeWrite { tenant: t.to_string(), records: vec![n], ..Default::default() }).await?, "the replacement was not written");
            let seen_i3 = |hash: &str| vec![("src/i1.rs".to_string(), hash.to_string(), true, Some("i3".to_string()))];
            let replaced = marks(m.id).await? == seen_i3("i1")
                && stale_of(m.id).await?.is_some()
                && marks(reviewed).await? == seen_i3("i1")
                && sibling_before == seen_i3("i2")
                && marks(sibling).await? == sibling_before;
            let kept_gone = replaced && vanished_after == (vec![("src/r1.rs".to_string(), "q1".to_string(), true, None), ("src/r3.rs".to_string(), "q3".to_string(), true, None)], true);
            let judged = kept_gone && own_after == (vec![("src/s1.rs".to_string(), "s1".to_string(), true, Some("s2".to_string()))], true)
                // Taken from the predecessor: the renamed file is followed; the one restored
                // since the reviser read it leaves the revision stale (written about `u2`).
                && taken_after == (vec![("src/u1.rs".to_string(), "u2".to_string(), true, Some("u1".to_string())), ("src/u3.rs".to_string(), "v1".to_string(), false, None)], true);
            Ok(unless(
                one && since == (Some(at), None, None)
                    && elsewhere == 0
                    // Another hash on a reference that is stale already: no transition, and
                    // still a change, so that it is audited.
                    && again.len() == 1
                    && again[0].seen_only
                    && again[0].seen_hash.as_deref() == Some("p3")
                    && !again[0].flagged
                    && !again[0].cleared
                    && seen.as_ref().is_some_and(|c| c.stale_since == Some(at) && c.seen_hash.as_deref() == Some("p3"))
                    && fresh
                    && renamed
                    && deleted
                    && transitions
                    && chained
                    && audited
                    && merged
                    && judged,
                || {
                    format!(
                        "first observation {flagged:?}; stale since {since:?}; {elsewhere} change(s) for another tenant or subject; seen again {again:?} → {seen:?}; cleared {cleared:?}; after the rename {lexer_refs:?}; after the deletion {other_refs:?}; a second file of a stale record reported with its state before: {transitions} ({other_file:?}); renames b→c then a→b in one batch: {} → {chain_refs:?}; the observation's audit event written: {audited}; a stale reference merged away by a rename clears its record: {merged} ({dropped:?} → {merge_refs:?}); revisions judged when stored: own {own_after:?}, inherited {taken_after:?}, renamed then deleted {vanished_after:?}",
                        renamed_chain.as_ref().map(|c| c.len().to_string()).unwrap_or_else(|e| format!("{e:#}"))
                    )
                },
            ))
        }
        .await,
    );
    r.outcome(
        "stale_records_are_left_out_of_search",
        "a record with a stale reference is left out by search and by the exact lookup unless the query asks for stale records, and is still read by id and listed (unless the list asks for fresh records only)",
        async {
            let id = linked("The scheduler wakes sleeping tasks through a timer wheel.", vec![CodeRef::new("src/timer.rs", "t1")]).await?;
            let ask = |stale: bool| {
                let e = &e;
                async move {
                    let hits = e
                        .recall(RecallRequest {
                            subject: Some(repo.into()),
                            query: "scheduler timer wheel sleeping tasks".into(),
                            k: Some(10),
                            analyze: Some(false),
                            include_stale: stale,
                            actor: Some("conformance".into()),
                            ..Default::default()
                        })
                        .await?
                        .hits;
                    Ok::<bool, anyhow::Error>(hits.iter().any(|h| h.memory.id == id))
                }
            };
            // A structured record about the same file, found by the exact lookup.
            let ticket = e
                .remember(RememberRequest {
                    subject: Some(repo.into()),
                    content: "Ticket KIT-7 tracks the timer wheel rewrite".into(),
                    structured: Some(Structured { record_type: "ticket".into(), attrs: serde_json::json!({ "ticket_id": "KIT-7" }) }),
                    code_refs: vec![CodeRef::new("src/timer.rs", "t1")],
                    actor: Some("conformance".into()),
                    source: Some("conformance".into()),
                    wait: true,
                    ..Default::default()
                })
                .await?
                .id;
            let exact = |stale: bool| {
                let e = &e;
                async move {
                    let hits = e
                        .recall(RecallRequest {
                            subject: Some(repo.into()),
                            query: "the ticket".into(),
                            k: Some(10),
                            analyze: Some(false),
                            exact: Some(ExactQuery { record_type: Some("ticket".into()), attrs: serde_json::json!({ "ticket_id": "KIT-7" }) }),
                            include_stale: stale,
                            actor: Some("conformance".into()),
                            ..Default::default()
                        })
                        .await?
                        .hits;
                    Ok::<bool, anyhow::Error>(hits.iter().any(|h| h.exact && h.memory.id == ticket))
                }
            };
            let before = ask(false).await? && exact(false).await?;
            store.code_refs_observe(t, repo, &[FileState::present("src/timer.rs", "t2")], at, &memhouse_core::traits::no_audit).await?;
            let (default, with_stale) = (ask(false).await? || exact(false).await?, ask(true).await? && exact(true).await?);
            // A list shows stale records unless it is asked for fresh ones only, and then the
            // filter is applied before the limit.
            let fresh = store.list(&ListQuery { tenant: tenant.clone(), subject: Some(repo.into()), limit: 1000, fresh_only: true, ..Default::default() }).await?;
            let fresh_only = !fresh.is_empty() && fresh.iter().all(|m| m.stale_since.is_none());
            let by_id = store.get(t, id).await?.is_some_and(|m| m.stale_since == Some(at));
            let listed = store.list(&ListQuery { tenant: tenant.clone(), subject: Some(repo.into()), limit: 100, ..Default::default() }).await?.iter().any(|m| m.id == id);
            Ok(unless(before && !default && with_stale && by_id && listed && fresh_only, || {
                format!(
                    "recalled before, by search and by exact lookup: {before}; by either when stale: {default}; by both with include_stale: {with_stale}; read by id with its mark: {by_id}; listed: {listed}; a list of fresh records only holds none that is stale: {fresh_only}"
                )
            }))
        }
        .await,
    );
    r.outcome(
        "code_refs_revalidate_and_travel",
        "revalidation gives a reference its new hash and clears the mark, unless the file was seen with another hash than the one confirmed; references are read by path; staleness marks are exported and imported with their record",
        async {
            let id = linked("The router matches paths through a radix tree.", vec![CodeRef::new("src/route.rs", "r1"), CodeRef::new("src/tree.rs", "n1")]).await?;
            store.code_refs_observe(t, repo, &[FileState::present("src/route.rs", "r2"), FileState::present("src/tree.rs", "n2")], at, &memhouse_core::traits::no_audit).await?;
            let at_path: Vec<(Uuid, CodeRef)> = store.code_refs_at(t, repo, &["src/route.rs".to_string()]).await?;
            let read = at_path.len() == 1 && at_path[0].0 == id && at_path[0].1.seen_hash.as_deref() == Some("r2") && store.code_refs_at("kit-someone-else", repo, &["src/route.rs".to_string()]).await?.is_empty();
            // Exported with its marks, and imported with them under a new id.
            let line = store.export_records(t, Some(repo), None, 1000).await?.into_iter().find(|l| l.id == id);
            let exported = line.as_ref().is_some_and(|l| l.code_refs.len() == 2 && l.code_refs.iter().all(|c| c.stale_since == Some(at) && c.seen_hash.is_some()));
            let mut copy = line.ok_or_else(|| anyhow::anyhow!("the record was not exported"))?;
            copy.id = Uuid::now_v7();
            copy.content = "The router matches paths through a radix tree (imported copy).".into();
            copy.content_hash = memhouse_core::engine::content_hash(&copy.content);
            store.import_records(&[ImportRow { record: copy.clone(), embedding: None, alt: None }]).await?;
            let imported = store.get(t, copy.id).await?.is_some_and(|m| m.stale_since == Some(at)) && store.representations(t, copy.id).await?.1 == copy.code_refs;
            // One reference by a given hash: the record stays stale for the other. Then the rest
            // by the hash last seen.
            let part = store.code_refs_revalidate(t, id, Some(&[CodeRef::new("src/route.rs", "r2")]), &memhouse_core::traits::no_revalidation_audit).await?.unwrap_or_default();
            let still = stale_of(id).await?.is_some();
            // A confirmation does not hide what was seen after the content it confirms: the
            // file is seen at `r3`, then confirmed at `r2` by a caller that read it before.
            // The reference stays stale, with the hash seen; confirmed at `r3`, it is fresh.
            store.code_refs_observe(t, repo, &[FileState::present("src/route.rs", "r3")], at, &memhouse_core::traits::no_audit).await?;
            let late = store.code_refs_revalidate(t, id, Some(&[CodeRef::new("src/route.rs", "r2")]), &memhouse_core::traits::no_revalidation_audit).await?.unwrap_or_default();
            let kept = late.iter().any(|c| c.path == "src/route.rs" && c.blob_hash == "r2" && c.stale_since.is_some() && c.seen_hash.as_deref() == Some("r3"));
            store.code_refs_revalidate(t, id, Some(&[CodeRef::new("src/route.rs", "r3")]), &memhouse_core::traits::no_revalidation_audit).await?;
            let all = store.code_refs_revalidate(t, id, None, &memhouse_core::traits::no_revalidation_audit).await?.unwrap_or_default();
            let done = stale_of(id).await?.is_none();
            let hashes = |refs: &[CodeRef]| refs.iter().map(|c| (c.path.clone(), c.blob_hash.clone(), c.stale_since.is_some())).collect::<Vec<_>>();
            let expected_part = vec![("src/route.rs".to_string(), "r2".to_string(), false), ("src/tree.rs".to_string(), "n1".to_string(), true)];
            let expected_all = vec![("src/route.rs".to_string(), "r3".to_string(), false), ("src/tree.rs".to_string(), "n2".to_string(), false)];
            // Seen changed and back again, the reference is not stale: a hash confirmed late
            // for the content in between is a conflict, and writes nothing.
            store.code_refs_observe(t, repo, &[FileState::present("src/tree.rs", "n9")], at, &memhouse_core::traits::no_audit).await?;
            store.code_refs_observe(t, repo, &[FileState::present("src/tree.rs", "n2")], at, &memhouse_core::traits::no_audit).await?;
            let ambiguous = store.code_refs_revalidate(t, id, Some(&[CodeRef::new("src/tree.rs", "n9")]), &memhouse_core::traits::no_revalidation_audit).await;
            let refused = ambiguous.as_ref().is_err_and(|e| memhouse_core::error::code_of(e) == memhouse_core::error::ErrorCode::Conflict)
                && hashes(&store.representations(t, id).await?.1) == expected_all;
            // A record that is no longer the committed version is not revalidated: checked by
            // the store on the row it writes, whatever the caller read before.
            let old = linked("The mailer retries a failed delivery three times.", vec![CodeRef::new("src/mail.rs", "m1")]).await?;
            store.code_refs_observe(t, repo, &[FileState::present("src/mail.rs", "m2")], at, &memhouse_core::traits::no_audit).await?;
            e.revise(ReviseRequest { tenant: Some(tenant.clone()), id: old, content: "The mailer retries a failed delivery five times.".into(), wait: true, ..Default::default() }).await?;
            let superseded = store.code_refs_revalidate(t, old, None, &memhouse_core::traits::no_revalidation_audit).await;
            let not_current = superseded.as_ref().is_err_and(|e| memhouse_core::error::code_of(e) == memhouse_core::error::ErrorCode::Conflict)
                && store.representations(t, old).await?.1.iter().all(|c| c.blob_hash == "m1" && c.stale_since.is_some());
            // Checked by a caller, then reported deleted, then confirmed with the hash checked:
            // the reference takes the hash and stays stale, until the file is seen with it.
            let removed = linked("The exporter writes one file per tenant.", vec![CodeRef::new("src/export.rs", "e1")]).await?;
            store.code_refs_observe(t, repo, &[FileState::present("src/export.rs", "e2")], at, &memhouse_core::traits::no_audit).await?;
            store.code_refs_observe(t, repo, &[FileState::deleted("src/export.rs")], at, &memhouse_core::traits::no_audit).await?;
            let after_deletion = store.code_refs_revalidate(t, removed, Some(&[CodeRef::new("src/export.rs", "e2")]), &memhouse_core::traits::no_revalidation_audit).await?.unwrap_or_default();
            let still_gone = after_deletion.iter().all(|c| c.blob_hash == "e2" && c.stale_since.is_some() && c.seen_hash.is_none()) && stale_of(removed).await?.is_some();
            store.code_refs_observe(t, repo, &[FileState::present("src/export.rs", "e2")], at, &memhouse_core::traits::no_audit).await?;
            let back_again = stale_of(removed).await?.is_none();
            let deleted_kept = still_gone && back_again;
            let unknown = store.code_refs_revalidate(t, Uuid::now_v7(), None, &memhouse_core::traits::no_revalidation_audit).await?.is_none() && store.code_refs_revalidate("kit-someone-else", id, None, &memhouse_core::traits::no_revalidation_audit).await?.is_none();
            let foreign = store.code_refs_revalidate(t, id, Some(&[CodeRef::new("src/absent.rs", "x")]), &memhouse_core::traits::no_revalidation_audit).await.is_err();
            Ok(unless(read && exported && imported && hashes(&part) == expected_part && still && kept && refused && not_current && deleted_kept && hashes(&all) == expected_all && done && unknown && foreign, || {
                format!(
                    "read by path: {read}; exported with marks: {exported}; imported with marks: {imported}; after one reference {:?} (still stale: {still}); a hash seen after the confirmed one kept the reference stale: {kept} ({late:?}); a hash for content seen before the file went back refused: {refused}; a superseded record refused: {not_current}; a hash confirmed after a deletion stays stale until the file is seen again: {deleted_kept} ({after_deletion:?}); after the rest {:?} (fresh: {done}); unknown record answered none: {unknown}; a path that is no reference refused: {foreign}",
                    hashes(&part),
                    hashes(&all)
                )
            }))
        }
        .await,
    );
    // The admin console (G20): sessions kept by the hash of their secret, the review queue,
    // and what the profile advisor measures.
    r.outcome(
        "sessions_review_queue_and_usage",
        "a session is stored, touched, purged and deleted by its id; the review queue lists a tenant's candidates and quarantined records newest first; usage counts what the store holds",
        async {
            let now = chrono::DateTime::from_timestamp_micros(chrono::Utc::now().timestamp_micros()).unwrap_or_default();
            let session = |id: &str| memhouse_core::identity::Session {
                id: format!("{id}-{}", Uuid::new_v4().simple()),
                tenant: t.into(),
                principal_id: "admin:kit".into(),
                key_id: "kit".into(),
                key_check: Some("kid.check".into()),
                created_at: now,
                expires_at: now + chrono::Duration::hours(1),
                last_seen_at: now,
            };
            let (live, mut ended, mut idle) = (session("live"), session("ended"), session("idle"));
            ended.expires_at = now - chrono::Duration::seconds(1);
            idle.last_seen_at = now - chrono::Duration::hours(3);
            for s in [&live, &ended, &idle] {
                store.session_put(s).await?;
            }
            let read = store.session_get(&live.id).await? == Some(live.clone()) && store.session_get("kit-no-such-session").await?.is_none();
            let twice = store.session_put(&live).await.is_err();
            store.session_touch(&live.id, now + chrono::Duration::minutes(2)).await?;
            store.session_touch(&live.id, now).await?;
            let touched = store.session_get(&live.id).await?.is_some_and(|s| s.last_seen_at == now + chrono::Duration::minutes(2));
            let by_end = store.sessions_purge(now, None).await?;
            let by_idle = store.sessions_purge(now, Some(now - chrono::Duration::hours(2))).await?;
            let kept = store.session_get(&live.id).await?.is_some() && store.session_get(&ended.id).await?.is_none() && store.session_get(&idle.id).await?.is_none();
            let deleted = store.session_delete(&live.id).await? && !store.session_delete(&live.id).await?;
            let sessions = read && twice && touched && by_end == 1 && by_idle == 1 && kept && deleted;

            // The queue: records in the asked states, of the tenant, newest first, by keyset.
            let queue = "review:kit";
            let before = store.usage(t).await?;
            let mut made = vec![];
            for (i, status) in [MemoryStatus::Quarantined, MemoryStatus::Candidate, MemoryStatus::Committed, MemoryStatus::Quarantined].into_iter().enumerate() {
                let mut n = NewMemory::new(
                    Memory {
                        id: Uuid::now_v7(),
                        tenant: t.into(),
                        subject: queue.into(),
                        kind: MemoryKind::Semantic,
                        status,
                        content: format!("review queue record {i}"),
                        session_id: None,
                        turn_ref: None,
                        occurred_at: None,
                        valid_from: now,
                        valid_to: None,
                        supersedes: None,
                        labels: vec![],
                        tags: vec![],
                        source: "conformance".into(),
                        confidence: 1.0,
                        metadata: serde_json::json!({}),
                        created_at: now + chrono::Duration::milliseconds(i as i64),
                        expires_at: None,
                        scope: Scope::default(),
                        provenance: Provenance::default(),
                        language: None,
                        stale_since: None,
                    },
                    memhouse_core::engine::content_hash(&format!("review queue record {i}")),
                );
                n.embedding = Some(vec![1.0; DIM]);
                made.push(n.memory.id);
                store.insert(&[n]).await?;
            }
            let both = [MemoryStatus::Candidate, MemoryStatus::Quarantined];
            let ids = |ms: &[Memory]| ms.iter().map(|m| m.id).collect::<Vec<_>>();
            let all = store.review_queue(t, &both, Some(queue), None, 10).await?;
            let first = store.review_queue(t, &both, None, None, 2).await?;
            let rest = match first.last() {
                Some(m) => store.review_queue(t, &both, Some(queue), Some((m.created_at, m.id)), 10).await?,
                None => vec![],
            };
            let quarantined = store.review_queue(t, &[MemoryStatus::Quarantined], Some(queue), None, 10).await?;
            let foreign = store.review_queue("kit-someone-else", &both, None, None, 10).await?;
            let queued = ids(&all) == vec![made[3], made[1], made[0]]
                && ids(&first) == vec![made[3], made[1]]
                && ids(&rest) == vec![made[0]]
                && ids(&quarantined) == vec![made[3], made[0]]
                && foreign.is_empty();
            let after = store.usage(t).await?;
            let counted = after.records == before.records + 4 && after.writes_last_hour >= 4 && after.largest_subject.as_ref().is_some_and(|(_, n)| *n >= 4);
            Ok(unless(sessions && queued && counted, || {
                format!(
                    "session read back: {read}; a second put of its id refused: {twice}; last use moved forward only: {touched}; purged {by_end} past its end and {by_idle} idle (expected 1 and 1); the live one kept: {kept}; deleted once: {deleted}; the queue: {:?}, first page {:?}, rest {:?}, quarantined {:?}, another tenant {} (made {made:?}); usage {before:?} then {after:?}",
                    ids(&all),
                    ids(&first),
                    ids(&rest),
                    ids(&quarantined),
                    foreign.len()
                )
            }))
        }
        .await,
    );
    r.outcome(
        "providers_and_the_external_id_map",
        "a context provider's row reads back with its audit event, a due provider is leased to one claimant at a time, its state and cursor are saved by the holder of the lease only, a change of its configuration or of `enabled` leaves the state, the schedule and the lease as stored (turning on a provider without a due time makes it due at the time given; one with a due time keeps it), an existing provider's subject prefix and kind are not changed, the external-id map is upserted by its key and read by object, by page and by status, a map write under a lease is refused once that lease is no longer held or the provider is gone, and removing a provider removes its map",
        async {
            use memhouse_core::intake::AuditEntry;
            use memhouse_core::provider::*;
            let now = chrono::Utc::now();
            let audit = |action: &str| AuditEntry { actor: "conformance".into(), action: action.into(), subject: None, memory_id: None, detail: serde_json::json!({ "provider": "kit-crm" }) };
            let mut p = ProviderRecord {
                tenant: tenant.clone(),
                name: "kit-crm".into(),
                kind: "hubspot".into(),
                principal_id: "agent:provider-kit-crm".into(),
                config: ProviderConfig { secret_env: "KIT_TOKEN".into(), subject_prefix: "kit-crm:".into(), objects: vec!["contact".into()], labels: vec!["crm ☂".into()], ..Default::default() },
                enabled: true,
                state: SyncState { status: "never".into(), ..Default::default() },
                next_due_at: Some(now - chrono::Duration::seconds(5)),
                lease_until: None,
                created_at: now,
                created_by: "conformance".into(),
                updated_at: now,
            };
            store.provider_put(&p, &audit("provider.add")).await?;
            let read = store.provider_get(t, "kit-crm").await?;
            let roundtrip = read.as_ref().is_some_and(|r| r.config == p.config && r.kind == p.kind && r.enabled && r.state.status == "never" && r.lease_until.is_none())
                && store.providers(Some(t)).await?.len() == 1
                && store.providers(Some("kit-someone-else")).await?.is_empty()
                && store.audit_find(t, "provider.add", "provider", "kit-crm").await?;
            // Due and free: claimed once; while leased, neither claimed again nor leased by hand.
            let claimed = store.provider_claim_due(now, 300).await?;
            let again = store.provider_claim_due(now, 300).await?;
            let by_hand = store.provider_lease(t, "kit-crm", now, 300).await?;
            let held = claimed.as_ref().and_then(|c| c.lease_until);
            let leased = claimed.as_ref().is_some_and(|c| c.name == "kit-crm") && held.is_some() && again.is_none() && by_hand.is_none();
            let held = held.unwrap_or(now);
            // Progress keeps the lease; the end of a run releases it and sets the next time.
            p.state = SyncState { cursor: Some("{\"step\":1}".into()), status: "ok".into(), last: SyncCounts { pulled: 3, created: 3, ..Default::default() }, ..Default::default() };
            let renewed = store.provider_progress(t, "kit-crm", &p.state, p.next_due_at, held, false, 300).await?;
            let mid = store.provider_get(t, "kit-crm").await?;
            // The lease given at the claim is spent once it is renewed: whoever still presents
            // it is a late worker, and writes nothing.
            let late_state = SyncState { cursor: Some("{\"step\":\"late\"}".into()), ..p.state.clone() };
            let late = store.provider_progress(t, "kit-crm", &late_state, None, held, true, 300).await;
            let fenced = late.is_err()
                && renewed.is_some_and(|r| r != held)
                && store.provider_get(t, "kit-crm").await?.is_some_and(|m| m.lease_until == renewed && m.state.cursor == p.state.cursor && m.next_due_at == mid.as_ref().and_then(|m| m.next_due_at));
            let later = now + chrono::Duration::seconds(900);
            let released = store.provider_progress(t, "kit-crm", &p.state, Some(later), renewed.unwrap_or(held), true, 300).await?;
            let done = store.provider_get(t, "kit-crm").await?;
            let progressed = mid.as_ref().is_some_and(|m| m.lease_until.is_some() && m.lease_until == renewed && m.state.cursor == p.state.cursor)
                && fenced
                && released.is_none()
                && done.as_ref().is_some_and(|d| d.lease_until.is_none() && d.state.last.created == 3 && d.next_due_at.is_some_and(|n| (n - later).num_milliseconds().abs() < 5))
                && store.provider_claim_due(now, 300).await?.is_none();
            // A lease that would end at the moment a released one did is still a different
            // lease: the holder of the released one does not write under it.
            let spent = renewed.unwrap_or(held);
            let anew = store.provider_lease(t, "kit-crm", spent - chrono::Duration::seconds(1), 1).await?;
            let progressed = progressed
                && anew.is_some_and(|a| a > spent)
                && store.provider_progress(t, "kit-crm", &late_state, None, spent, true, 300).await.is_err()
                && store.provider_get(t, "kit-crm").await?.is_some_and(|m| m.lease_until == anew && m.state.cursor == p.state.cursor);
            // An administrator's change while the lease is held, made from a copy of the row
            // read before the sync wrote: only the configuration and the principal are taken
            // from it. The cursor, the schedule, the lease and `enabled` stay as stored.
            let before = store.provider_get(t, "kit-crm").await?;
            let stale = ProviderRecord {
                config: ProviderConfig { interval_secs: Some(60), ..p.config.clone() },
                principal_id: "agent:provider-kit-crm-2".into(),
                enabled: false,
                state: SyncState { cursor: Some("{\"step\":\"stale\"}".into()), status: "never".into(), ..Default::default() },
                next_due_at: None,
                lease_until: None,
                ..p.clone()
            };
            let configured = store.provider_configure(&stale, false, &audit("provider.add")).await?;
            let untouched = |m: &ProviderRecord| before.as_ref().is_some_and(|b| m.state == b.state && m.lease_until == b.lease_until && m.lease_until == anew && m.next_due_at == b.next_due_at);
            let off = store.provider_set_enabled(t, "kit-crm", false, now, &audit("provider.disable")).await?;
            let not_due = store.provider_claim_due(now + chrono::Duration::days(1), 300).await?.is_none();
            let on = store.provider_set_enabled(t, "kit-crm", true, now, &audit("provider.enable")).await?;
            let admin = configured.config.interval_secs == Some(60)
                && configured.principal_id == "agent:provider-kit-crm-2"
                && configured.enabled
                && untouched(&configured)
                && store.provider_get(t, "kit-crm").await?.is_some_and(|m| m == configured)
                && off.as_ref().is_some_and(|m| !m.enabled && untouched(m) && m.config == configured.config)
                && not_due
                && on.as_ref().is_some_and(|m| m.enabled && untouched(m))
                && store.provider_set_enabled(t, "kit-no-such", true, now, &audit("provider.enable")).await?.is_none()
                && store.provider_get(t, "kit-no-such").await?.is_none()
                && store.audit_find(t, "provider.disable", "provider", "kit-crm").await?;
            // The kind and the subject prefix of a provider that exists are not changed: the
            // call is refused and writes nothing, also not the rest of that configuration.
            let other_prefix = ProviderRecord { config: ProviderConfig { subject_prefix: "elsewhere:".into(), interval_secs: Some(77), ..p.config.clone() }, ..p.clone() };
            let other_kind = ProviderRecord { kind: "zendesk".into(), config: ProviderConfig { interval_secs: Some(78), ..p.config.clone() }, ..p.clone() };
            let refused_prefix = store.provider_configure(&other_prefix, false, &audit("provider.add")).await;
            let refused_kind = store.provider_configure(&other_kind, false, &audit("provider.add")).await;
            // Its account is not changed either where the caller says so; it may be otherwise.
            let other_account = ProviderRecord { config: ProviderConfig { base_url: Some("https://other.example.test".into()), ..configured.config.clone() }, ..configured.clone() };
            let refused_account = store.provider_configure(&other_account, true, &audit("provider.add")).await;
            let same_account = store.provider_configure(&configured, true, &audit("provider.add")).await.is_ok_and(|m| m.config == configured.config);
            let admin = admin
                && same_account
                && refused_account.is_err_and(|e| memhouse_core::error::code_of(&e) == memhouse_core::error::ErrorCode::Conflict)
                && refused_prefix.is_err_and(|e| memhouse_core::error::code_of(&e) == memhouse_core::error::ErrorCode::Conflict)
                && refused_kind.is_err()
                && store.provider_get(t, "kit-crm").await?.is_some_and(|m| m.config == configured.config && m.kind == "hubspot");
            // Turned on without a due time, a provider is due at the time given; with one, it
            // keeps it (checked above: `untouched`).
            let idle = ProviderRecord { name: "kit-idle".into(), enabled: false, next_due_at: None, lease_until: None, ..p.clone() };
            store.provider_put(&idle, &audit("provider.add")).await?;
            let when = now + chrono::Duration::seconds(42);
            let woken = store.provider_set_enabled(t, "kit-idle", true, when, &audit("provider.enable")).await?;
            let admin = admin && woken.is_some_and(|m| m.enabled && m.next_due_at.is_some_and(|n| (n - when).num_milliseconds().abs() < 5)) && store.provider_delete(t, "kit-idle", &audit("provider.remove")).await?;
            // The lease still works for its holder after those changes.
            let admin = admin && store.provider_progress(t, "kit-crm", &p.state, Some(later), anew.unwrap_or(spent), false, 300).await.is_ok_and(|l| l.is_some());
            let current = store.provider_get(t, "kit-crm").await?.and_then(|m| m.lease_until).unwrap_or(spent);
            // The map.
            let row = |object: &str, id: &str, facet: &str, status: ExternalStatus| ExternalId {
                tenant: tenant.clone(),
                provider: "kit-crm".into(),
                object: object.into(),
                external_id: id.into(),
                facet: facet.into(),
                subject: format!("kit-crm:{object}:{id}"),
                record_id: (!status.is_tombstone()).then(Uuid::new_v4),
                content_hash: (!status.is_tombstone()).then(|| "ab".repeat(32)),
                status,
                external_updated_at: Some(now),
                synced_at: now,
            };
            let mut rows = vec![
                row("contact", "10", "name", ExternalStatus::Active),
                row("contact", "10", "stage", ExternalStatus::Pending),
                row("contact", "9", "name", ExternalStatus::Active),
                row("contact", "B", "", ExternalStatus::Deleted),
                row("ticket", "7", "status", ExternalStatus::Held),
            ];
            store.external_ids_put(&rows).await?;
            // The same key again replaces the row.
            rows[1].status = ExternalStatus::Active;
            store.external_ids_put(&rows[1..2]).await?;
            let of = store.external_ids_of(t, "kit-crm", "contact", "10").await?;
            let all = store.external_ids_page(t, "kit-crm", None, 10).await?;
            let first = store.external_ids_page(t, "kit-crm", None, 2).await?;
            let rest = match first.last() {
                Some(l) => store.external_ids_page(t, "kit-crm", Some((&l.object, &l.external_id, &l.facet)), 10).await?,
                None => vec![],
            };
            let keys = |v: &[ExternalId]| v.iter().map(|e| format!("{}/{}/{}", e.object, e.external_id, e.facet)).collect::<Vec<_>>();
            let counts: std::collections::HashMap<ExternalStatus, u64> = store.external_id_counts(t, "kit-crm").await?.into_iter().collect();
            let live = store.external_objects(t, "kit-crm", "contact", None, 10).await?;
            let live_after = store.external_objects(t, "kit-crm", "contact", Some("10"), 10).await?;
            let mapped = of.len() == 2
                && of.iter().all(|e| e.status == ExternalStatus::Active && e.record_id.is_some())
                && keys(&all) == ["contact/10/name", "contact/10/stage", "contact/9/name", "contact/B/", "ticket/7/status"]
                && keys(&first) == ["contact/10/name", "contact/10/stage"]
                && keys(&rest) == ["contact/9/name", "contact/B/", "ticket/7/status"]
                && all[3].record_id.is_none()
                && all[3].content_hash.is_none()
                && counts.get(&ExternalStatus::Active) == Some(&3)
                && counts.get(&ExternalStatus::Deleted) == Some(&1)
                && counts.get(&ExternalStatus::Held) == Some(&1)
                && live == ["10", "9"]
                && live_after == ["9"]
                && store.external_ids_page("kit-someone-else", "kit-crm", None, 10).await?.is_empty();
            // A sync's map write: taken from the holder of the lease, refused from a worker
            // whose lease is spent (the row keeps what the holder wrote) and for rows of
            // another provider than the one whose lease is presented.
            let mut by_holder = rows[2].clone();
            by_holder.content_hash = Some("cd".repeat(32));
            store.external_ids_put_leased(std::slice::from_ref(&by_holder), current).await?;
            let mut by_late = rows[2].clone();
            by_late.content_hash = Some("ef".repeat(32));
            let late_map = store.external_ids_put_leased(std::slice::from_ref(&by_late), spent).await;
            let mut foreign = rows[2].clone();
            foreign.provider = "kit-other".into();
            let mixed = store.external_ids_put_leased(&[by_late.clone(), foreign], current).await;
            let fenced_map = late_map.is_err()
                && mixed.is_err()
                && store.external_ids_put_leased(&[], spent).await.is_ok()
                && store.external_ids_of(t, "kit-crm", "contact", "9").await?.first().is_some_and(|e| e.content_hash == by_holder.content_hash)
                && store.external_ids_page(t, "kit-other", None, 10).await?.is_empty();
            let removed = store.provider_delete(t, "kit-crm", &audit("provider.remove")).await?
                && !store.provider_delete(t, "kit-crm", &audit("provider.remove")).await?
                && store.provider_get(t, "kit-crm").await?.is_none()
                && store.external_ids_page(t, "kit-crm", None, 10).await?.is_empty();
            // A sync that outlives its provider leaves no row behind.
            let removed = removed && store.external_ids_put_leased(std::slice::from_ref(&by_holder), current).await.is_err() && store.external_ids_page(t, "kit-crm", None, 10).await?.is_empty();
            Ok(unless(roundtrip && leased && progressed && admin && mapped && fenced_map && removed, || {
                format!(
                    "row read back with its audit event: {roundtrip}; leased to one claimant: {leased} (claimed {:?}, again {:?}, by hand {by_hand:?}); state saved, a late writer refused and the lease released: {progressed}; a change of the configuration or of enabled leaves state, schedule and lease: {admin}; a map write under a lease that is not held is refused: {fenced_map}; map: {mapped} (all {:?}, first {:?}, rest {:?}, live {live:?} then {live_after:?}, counts {counts:?}); removed with its map: {removed}",
                    claimed.map(|c| c.name),
                    again.map(|c| c.name),
                    keys(&all),
                    keys(&first),
                    keys(&rest)
                )
            }))
        }
        .await,
    );
    r.outcome(
        "held_commitments_are_read_and_changed_with_their_audit_event",
        "commitments held until fulfilled are read by subject, status, the object they name, the object that fulfilled them and their due date, soonest due first, and only those that carry the server's mark; a change is made together with its audit event, only while the record is still what the change was planned on, and under a provider's lease only while that lease is held",
        async {
            use memhouse_core::commitment::{self, CommitmentQuery, CommitmentRef, ProviderFence};
            use memhouse_core::intake::AuditEntry;
            use memhouse_core::provider::{ProviderConfig, ProviderRecord, SyncState};
            let now = chrono::Utc::now();
            let subject = "kit:promises";
            let record = |n: i64, kind: MemoryKind, status: MemoryStatus, c: serde_json::Value| {
                let at = now + chrono::Duration::milliseconds(n);
                let memory = Memory {
                    id: Uuid::now_v7(),
                    tenant: tenant.clone(),
                    subject: subject.into(),
                    kind,
                    status,
                    content: format!("Promise number {n} of the kit."),
                    session_id: None,
                    turn_ref: None,
                    occurred_at: Some(at),
                    valid_from: at,
                    valid_to: None,
                    supersedes: None,
                    labels: vec![],
                    tags: vec![],
                    source: "conformance".into(),
                    confidence: 1.0,
                    metadata: serde_json::json!({ "commitment": c, "held": "commitment", "note": "kept ☂" }),
                    created_at: at,
                    expires_at: None,
                    scope: Scope::default(),
                    provenance: Provenance::default(),
                    language: None,
                    stale_since: None,
                };
                NewMemory::new(memory, memhouse_core::engine::content_hash(&format!("kit-promise-{n}-{}", Uuid::new_v4().simple())))
            };
            let stamp = |days: i64| commitment::stamp(now + chrono::Duration::days(days));
            let ticket = |id: &str| CommitmentRef::new("kit-desk", "ticket", id);
            let held = |due: i64, r: Option<&str>| {
                let mut c = serde_json::json!({ "held": true, "due_at": stamp(due) });
                if let Some(id) = r {
                    c["ref"] = serde_json::json!(ticket(id));
                }
                c
            };
            let rows = vec![
                record(1, MemoryKind::Commitment, MemoryStatus::Candidate, held(5, Some("10"))),
                record(2, MemoryKind::Commitment, MemoryStatus::Candidate, held(-2, Some("11"))),
                record(3, MemoryKind::Commitment, MemoryStatus::Candidate, held(-1, None)),
                // Not held here: no mark, a mark that is not the JSON value `true` (a text, and
                // below a number), another kind, another status.
                record(4, MemoryKind::Commitment, MemoryStatus::Candidate, serde_json::json!({ "due_at": stamp(-3), "ref": ticket("10") })),
                record(5, MemoryKind::Commitment, MemoryStatus::Candidate, serde_json::json!({ "held": "true", "due_at": stamp(-3) })),
                record(6, MemoryKind::Semantic, MemoryStatus::Candidate, held(-3, Some("10"))),
                record(7, MemoryKind::Commitment, MemoryStatus::Rejected, held(-3, Some("10"))),
                record(8, MemoryKind::Commitment, MemoryStatus::Candidate, serde_json::json!({ "held": 1, "due_at": stamp(-3) })),
            ];
            store.insert(&rows).await?;
            let id = |i: usize| rows[i].memory.id;
            let q = |f: &dyn Fn(&mut CommitmentQuery)| {
                let mut q = CommitmentQuery { tenant: tenant.clone(), statuses: vec![MemoryStatus::Candidate], limit: 10, ..Default::default() };
                f(&mut q);
                q
            };
            let ids = |v: Vec<Memory>| v.into_iter().map(|m| m.id).collect::<Vec<_>>();
            let all = ids(store.commitments(&q(&|_| {})).await?);
            let of_subject = ids(store.commitments(&q(&|q| q.subject = Some(subject.into()))).await?);
            let elsewhere = ids(store.commitments(&q(&|q| q.subject = Some("kit:nobody".into()))).await?);
            let named = ids(store.commitments(&q(&|q| q.reference = Some(ticket("10")))).await?);
            let unlinked = ids(store.commitments(&q(&|q| q.unlinked = true)).await?);
            let due = ids(store.commitments(&q(&|q| q.due_before = Some(now))).await?);
            let one = ids(store.commitments(&q(&|q| q.limit = 1)).await?);
            // The start is in the range, the end is not: records 1 and 2, not 3.
            let ms = |n| now + chrono::Duration::milliseconds(n);
            let open_ended = ids(store.commitments(&q(&|q| q.occurred = Some((DateTime::<Utc>::MIN_UTC, ms(3))))).await?);
            let ranged = ids(store.commitments(&q(&|q| q.occurred = Some((ms(1), ms(3))))).await?);
            let other_tenant = ids(store.commitments(&CommitmentQuery { tenant: format!("{tenant}-other"), ..q(&|_| {}) }).await?);
            // Page by page, each from where the one before ended: every record once, in order.
            let mut paged = vec![];
            let mut after = None;
            loop {
                let page = store.commitments(&CommitmentQuery { after: after.clone(), limit: 1, ..q(&|_| {}) }).await?;
                let Some(m) = page.last() else { break };
                after = Some(commitment::position(m));
                paged.extend(ids(page));
                if paged.len() > rows.len() {
                    break;
                }
            }
            // Soonest due first: 11 (two days ago), the unlinked one (yesterday), 10 (in five days).
            let read = all == [id(1), id(2), id(0)]
                && of_subject == all
                && elsewhere.is_empty()
                && named == [id(0)]
                && unlinked == [id(2)]
                && due == [id(1), id(2)]
                && one == [id(1)]
                && ranged == [id(1), id(0)]
                && open_ended == [id(1), id(0)]
                && paged == all
                && other_tenant.is_empty();

            // A change and its event, together.
            let open = store.get(t, id(0)).await?.ok_or_else(|| anyhow::anyhow!("a held commitment is gone"))?;
            let fulfil = commitment::fulfil(&open, "agent:provider-kit-desk", serde_json::json!(ticket("10")), now);
            let before = store.audit_log(t, 100_000).await?.len();
            let done = store.commitments_apply(t, std::slice::from_ref(&fulfil), None).await?;
            let after = store.get(t, id(0)).await?;
            let changed = done == [id(0)]
                && after.as_ref().is_some_and(|m| {
                    m.status == MemoryStatus::Committed
                        && commitment::state(m) == Some(commitment::CommitmentState::Fulfilled)
                        && m.metadata["note"] == "kept ☂"
                        && m.metadata.get("held").is_none()
                        && m.content == open.content
                })
                && store.audit_log(t, 100_000).await?.len() == before + 1
                && store.audit_find(t, "commitment.fulfil", "fulfilled_at", &commitment::stamp(now)).await?;
            // The same change again, and a change planned on what the record no longer is
            // (it was expired in between): neither is made, and neither leaves an event.
            let stale = store.get(t, id(1)).await?.ok_or_else(|| anyhow::anyhow!("a held commitment is gone"))?;
            let expire = commitment::expire(&stale, "system", "due", None, now);
            let late = commitment::fulfil(&stale, "agent:provider-kit-desk", serde_json::json!(ticket("11")), now);
            let first_wins = store.commitments_apply(t, std::slice::from_ref(&expire), None).await? == [id(1)];
            let events = store.audit_log(t, 100_000).await?.len();
            let again = store.commitments_apply(t, &[fulfil.clone(), late, expire.clone()], None).await?;
            let unchanged = first_wins
                && again.is_empty()
                && store.audit_log(t, 100_000).await?.len() == events
                && store.get(t, id(1)).await?.is_some_and(|m| m.status == MemoryStatus::Expired && commitment::state(&m) == Some(commitment::CommitmentState::Expired));
            // Of the expired ones, those a recall may list: due, not long ago, and accepted.
            // The records of other statuses are read as without the condition.
            let mut proposed = record(9, MemoryKind::Commitment, MemoryStatus::Candidate, held(-1, Some("12")));
            proposed.memory.metadata["review"] = serde_json::json!(true);
            let waiting = proposed.memory.clone();
            store.insert(&[proposed]).await?;
            let both = |since| CommitmentQuery { statuses: vec![MemoryStatus::Candidate, MemoryStatus::Expired], overdue_since: since, ..q(&|_| {}) };
            let day = chrono::Duration::days(1);
            let recent = ids(store.commitments(&both(Some(now - day))).await?);
            let later = ids(store.commitments(&both(Some(now + day))).await?);
            // A change planned before a reviewer spoke, or after, is not made on the other.
            let mut accepted = waiting.clone();
            accepted.metadata.as_object_mut().map(|o| o.remove("review"));
            let as_planned = store.commitments_apply(t, &[commitment::expire(&accepted, "system", "due", None, now)], None).await?.is_empty();
            let ended = store.commitments_apply(t, &[commitment::expire(&waiting, "system", "due", None, now)], None).await? == [waiting.id];
            let without = ids(store.commitments(&both(Some(now - day))).await?);
            let every = ids(store.commitments(&both(None)).await?);
            let narrowed = recent.len() == 3
                && recent.contains(&id(1))
                && later.len() == 2
                && !later.contains(&id(1))
                && as_planned
                && ended
                && without == [id(1), id(2)]
                && every.len() == 3
                && every.contains(&waiting.id);
            let by = ids(store.commitments(&CommitmentQuery { statuses: vec![MemoryStatus::Committed], fulfilled_by: Some(ticket("10")), ..q(&|_| {}) }).await?);
            let none_by = ids(store.commitments(&CommitmentQuery { statuses: vec![MemoryStatus::Committed], fulfilled_by: Some(ticket("11")), ..q(&|_| {}) }).await?);
            // A record that is not a commitment, or not in the status the change was planned
            // on, is never changed, whatever the change says.
            let wrong_kind = store.get(t, id(5)).await?.ok_or_else(|| anyhow::anyhow!("a record is gone"))?;
            let mut forged = commitment::fulfil(&wrong_kind, "kit", serde_json::json!(ticket("10")), now);
            forged.from = MemoryStatus::Candidate;
            let refused_kind = store.commitments_apply(t, &[forged], None).await?.is_empty()
                && store.get(t, id(5)).await?.is_some_and(|m| m.status == MemoryStatus::Candidate);

            // Planned under other labels: not made. Marked `together`: all or none, also when
            // one names a record that is not there, whatever else the call changes.
            let pair = [record(20, MemoryKind::Commitment, MemoryStatus::Candidate, held(6, None)), record(21, MemoryKind::Commitment, MemoryStatus::Candidate, held(6, None))];
            store.insert(&pair).await?;
            let [a, b] = [&pair[0].memory, &pair[1].memory];
            let relabelled = Memory { labels: vec!["kit-restricted".into()], ..a.clone() };
            let by_label = store.commitments_apply(t, &[commitment::expire(&relabelled, "system", "due", None, now)], None).await?.is_empty();
            let planned = commitment::reword(a, b, "conformance", serde_json::json!({}));
            let mut with_gone = planned.clone();
            with_gone.push(commitment::CommitmentChange { id: Uuid::now_v7(), ..planned[0].clone() });
            let mut with_stale = commitment::reword(a, b, "conformance", serde_json::json!({}));
            with_stale.push(commitment::CommitmentChange { together: true, ..commitment::expire(&stale, "system", "due", None, now) });
            let events = store.audit_log(t, 100_000).await?.len();
            let none_made = store.commitments_apply(t, &with_gone, None).await?.is_empty()
                && store.commitments_apply(t, &with_stale, None).await?.is_empty()
                && store.audit_log(t, 100_000).await?.len() == events
                && store.get(t, a.id).await?.is_some_and(|m| m.status == MemoryStatus::Candidate);
            let all_made = store.commitments_apply(t, &planned, None).await?.len() == planned.len()
                && store.audit_log(t, 100_000).await?.len() == events + planned.len()
                && store.get(t, a.id).await?.is_some_and(|m| m.status == MemoryStatus::Rejected);
            let whole = by_label && none_made && all_made;

            // Under a provider's lease: written while it is held, refused once it is not.
            let audit = AuditEntry { actor: "conformance".into(), action: "provider.add".into(), subject: None, memory_id: None, detail: serde_json::json!({ "provider": "kit-desk" }) };
            let p = ProviderRecord {
                tenant: tenant.clone(),
                name: "kit-desk".into(),
                kind: "zendesk".into(),
                principal_id: "agent:provider-kit-desk".into(),
                config: ProviderConfig { secret_env: "KIT_TOKEN".into(), subject_prefix: "kit-desk:".into(), ..Default::default() },
                enabled: true,
                state: SyncState { status: "never".into(), ..Default::default() },
                next_due_at: None,
                lease_until: None,
                created_at: now,
                created_by: "conformance".into(),
                updated_at: now,
            };
            store.provider_put(&p, &audit).await?;
            let lease = store.provider_lease(t, "kit-desk", now, 300).await?.ok_or_else(|| anyhow::anyhow!("a free provider was not leased"))?;
            let third = store.get(t, id(2)).await?.ok_or_else(|| anyhow::anyhow!("a held commitment is gone"))?;
            let cancel = commitment::expire(&third, "agent:provider-kit-desk", "object_deleted", Some(serde_json::json!(ticket("12"))), now);
            let not_held = ProviderFence { provider: "kit-desk".into(), lease: lease + chrono::Duration::seconds(1) };
            let no_provider = ProviderFence { provider: "kit-no-such".into(), lease };
            let events = store.audit_log(t, 100_000).await?.len();
            let refused_a = store.commitments_apply(t, std::slice::from_ref(&cancel), Some(&not_held)).await;
            let refused_b = store.commitments_apply(t, std::slice::from_ref(&cancel), Some(&no_provider)).await;
            let conflict = |r: &anyhow::Result<Vec<Uuid>>| r.as_ref().is_err_and(|e| memhouse_core::error::code_of(e) == memhouse_core::error::ErrorCode::Conflict);
            let fenced = conflict(&refused_a)
                && conflict(&refused_b)
                && store.audit_log(t, 100_000).await?.len() == events
                && store.get(t, id(2)).await?.is_some_and(|m| m.status == MemoryStatus::Candidate)
                && store.commitments_apply(t, std::slice::from_ref(&cancel), Some(&ProviderFence { provider: "kit-desk".into(), lease })).await? == [id(2)]
                && store.get(t, id(2)).await?.is_some_and(|m| m.status == MemoryStatus::Expired && m.metadata["commitment"]["expired_reason"] == "object_deleted");
            store.provider_delete(t, "kit-desk", &AuditEntry { action: "provider.remove".into(), ..audit }).await?;
            Ok(unless(read && narrowed && changed && unchanged && by == [id(0)] && none_by.is_empty() && refused_kind && whole && fenced, || {
                format!(
                    "read as asked: {read} (all {} of 3, named {}, unlinked {}, due {}); of the expired only those to recall: {narrowed}; changed with its event: {changed}; a stale or repeated change left alone: {unchanged}; read by what fulfilled it: {}; another kind left alone: {refused_kind}; labels compared ({by_label}) and changes marked together made all ({all_made}) or none ({none_made}); held to the lease: {fenced}",
                    all.len(),
                    named.len(),
                    unlinked.len(),
                    due.len(),
                    by == [id(0)]
                )
            }))
        }
        .await,
    );
    r.outcome(
        "relationships_decide_alike",
        "the relationships a store returns for one principal and one subject lead to the decision that all of them lead to; changes sent at once are numbered one after the other; ended ones, and another tenant's, are not returned; what matches is ended as one audited change",
        relationships(&store, &tenant).await,
    );
    r.outcome(
        "limits_of_each_search",
        "searches sent together are each answered under their own grants and session, whichever comes first: a grant for one subject is not lost, and is none for another; a reader of no session reads what was noted in one, and a reader of another session does not",
        async {
            let tenant = format!("{tenant}-grants");
            let mut rows = vec![];
            for subject in ["kit:customer", "kit:org"] {
                let now = chrono::Utc::now();
                let memory = Memory {
                    id: Uuid::now_v7(),
                    tenant: tenant.clone(),
                    subject: subject.into(),
                    kind: MemoryKind::Semantic,
                    status: MemoryStatus::Committed,
                    content: format!("The router of {subject} was reset."),
                    session_id: None,
                    turn_ref: None,
                    occurred_at: None,
                    valid_from: now,
                    valid_to: None,
                    supersedes: None,
                    labels: vec![],
                    tags: vec![],
                    source: "conformance".into(),
                    confidence: 1.0,
                    metadata: serde_json::json!({}),
                    created_at: now,
                    expires_at: None,
                    scope: Scope { agent: Some("agent:kit-a".into()), ..Default::default() },
                    provenance: Provenance::default(),
                    language: None,
                    stale_since: None,
                };
                rows.push(NewMemory::new(memory, memhouse_core::engine::content_hash(subject)));
            }
            store.insert(&rows).await?;
            let search = |subject: &str, granted: bool| SearchQuery {
                tenant: tenant.clone(),
                subject: subject.into(),
                text: "router reset".into(),
                embedding: None,
                kinds: None,
                tags: None,
                denied_labels: vec![],
                as_of: None,
                valid_at: chrono::Utc::now() + chrono::Duration::seconds(5),
                mode: RetrievalMode::Keyword,
                per_retriever: 10,
                limit: 10,
                rrf_k: 60.0,
                keyword_weight: 1.0,
                vector_weight: 1.0,
                windows: vec![],
                scope: Scope { agent: Some("agent:kit-b".into()), ..Default::default() },
                include_candidates: false,
                shared_agents: if granted { vec![shared_key("agent:kit-a", None)] } else { vec![] },
                with_vectors: false,
                include_stale: false,
                terms: false,
                current_only: false,
            };
            let mut wrong = vec![];
            for granted in [[false, true], [true, false], [true, true], [false, false]] {
                let got = store.search_many(&[search("kit:customer", granted[0]), search("kit:org", granted[1])]).await?;
                let found: Vec<bool> = got.iter().map(|hits| !hits.is_empty()).collect();
                if found != granted {
                    wrong.push(format!("granted {granted:?}, found {found:?}"));
                }
            }
            let mut noted = rows[0].clone();
            noted.memory.id = Uuid::now_v7();
            noted.memory.subject = "kit:session".into();
            noted.memory.scope = Scope { session: Some("kit-1".into()), ..Default::default() };
            noted.content_hash = memhouse_core::engine::content_hash("kit:session");
            store.insert(&[noted]).await?;
            let of_session = |session: &str| SearchQuery { scope: Scope { session: Some(session.into()), ..Default::default() }, ..search("kit:session", false) };
            for sessions in [[memhouse_core::access::NOBODY, "kit-2"], ["kit-2", memhouse_core::access::NOBODY], ["kit-1", "kit-2"]] {
                let got = store.search_many(&sessions.map(of_session)).await?;
                let found: Vec<bool> = got.iter().map(|hits| !hits.is_empty()).collect();
                if found != sessions.map(|s| s != "kit-2") {
                    wrong.push(format!("read as {sessions:?}, found {found:?}"));
                }
            }
            Ok(unless(wrong.is_empty(), || wrong.join("; ")))
        }
        .await,
    );
    r.outcome(
        "terms_a_text_names",
        "a probe for terms (`SearchQuery::terms`) gives the committed taxonomic records of the subject with a name that occurs in the prepared text between spaces, exactly as it is written there: not a candidate or a rejected one, whatever the reader asks to see, nor another type or subject, nor one with a label the reader is denied; the one with the longest such name first, then newest first, within the limit, with metadata of any shape beside them, and next to a search of the same call without changing it; with `current_only`, a probe for a time in the past gives no superseded version, nor does one take a place of the limit",
        async {
            let tenant = format!("{tenant}-terms");
            let now = chrono::Utc::now();
            let row = |content: &str, terms: serde_json::Value, age: i64, f: &dyn Fn(&mut Memory)| {
                let mut memory = Memory {
                    id: Uuid::now_v7(),
                    tenant: tenant.clone(),
                    subject: "kit:terms".into(),
                    kind: MemoryKind::Taxonomic,
                    status: MemoryStatus::Committed,
                    content: content.into(),
                    session_id: None,
                    turn_ref: None,
                    occurred_at: None,
                    valid_from: now - chrono::Duration::hours(age),
                    valid_to: None,
                    supersedes: None,
                    labels: vec![],
                    tags: vec![],
                    source: "conformance".into(),
                    confidence: 1.0,
                    metadata: serde_json::json!({ memhouse_core::terms::KEY: terms }),
                    created_at: now - chrono::Duration::hours(age),
                    expires_at: None,
                    scope: Scope::default(),
                    provenance: Provenance::default(),
                    language: None,
                    stale_since: None,
                };
                f(&mut memory);
                NewMemory::new(memory, memhouse_core::engine::content_hash(content))
            };
            let arr = serde_json::json!(["annual recurring revenue", "arr"]);
            let rows = [
                row("t0", arr.clone(), 1, &|_| {}),
                row("t1", serde_json::json!(["100% größe", "r&d_x"]), 2, &|_| {}),
                row("t2", arr.clone(), 3, &|m| m.labels = vec!["secret".into()]),
                row("t3", arr.clone(), 4, &|m| m.status = MemoryStatus::Candidate),
                row("t4", arr.clone(), 5, &|m| m.status = MemoryStatus::Rejected),
                row("t5", arr.clone(), 6, &|m| m.kind = MemoryKind::Semantic),
                row("t6", arr.clone(), 7, &|m| m.subject = "kit:other".into()),
                row("t7", serde_json::json!("arr"), 8, &|_| {}),
                row("t8", serde_json::json!([5, null, "", true, { "arr": 1 }]), 0, &|_| {}),
                row("t9", serde_json::json!({ "arr": "arr" }), 10, &|_| {}),
                row("t10", serde_json::json!(["big arr"]), 20, &|_| {}),
                row("zed now", serde_json::json!(["zed"]), 30, &|_| {}),
                row("zed then", serde_json::json!(["zed"]), 21, &|m| m.status = MemoryStatus::Superseded),
            ];
            store.insert(&rows).await?;
            let probe = |text: &str, denied: &[&str], limit: usize| SearchQuery {
                tenant: tenant.clone(),
                subject: "kit:terms".into(),
                text: text.into(),
                embedding: None,
                kinds: None,
                tags: None,
                denied_labels: denied.iter().map(|l| l.to_string()).collect(),
                as_of: None,
                valid_at: chrono::Utc::now() + chrono::Duration::seconds(5),
                mode: RetrievalMode::Keyword,
                per_retriever: 10,
                limit,
                rrf_k: 60.0,
                keyword_weight: 1.0,
                vector_weight: 1.0,
                windows: vec![],
                scope: Scope::default(),
                include_candidates: true,
                shared_agents: vec![],
                with_vectors: false,
                include_stale: false,
                terms: true,
                current_only: false,
            };
            let mut wrong = vec![];
            for (text, denied, limit, want) in [
                (" what is arr now ", &[][..], 10, &["t0", "t2"][..]),
                (" what is arr now ", &["secret"][..], 10, &["t0"][..]),
                (" what is arr now ", &[][..], 1, &["t0"][..]),
                (" is 5 or true or null in arr ", &[][..], 1, &["t0"][..]),
                (" the annual recurring revenue ", &["secret"][..], 10, &["t0"][..]),
                (" annual recurring\nrevenue barrel ARR ", &[][..], 10, &[][..]),
                (" is big arr big ", &["secret"][..], 10, &["t10", "t0"][..]),
                (" is big arr big ", &[][..], 1, &["t10"][..]),
                (" is it 100% größe ", &[][..], 10, &["t1"][..]),
                (" is it 1000 größe or r&dax ", &[][..], 10, &[][..]),
                ("", &[][..], 10, &[][..]),
            ] {
                let search = SearchQuery { terms: false, text: "t5".into(), ..probe("", &[], 10) };
                let got = store.search_many(&[search.clone(), probe(text, denied, limit)]).await?;
                let [beside, named] = got.as_slice() else {
                    wrong.push(format!("two probes for {text:?} were answered with {} lists", got.len()));
                    continue;
                };
                let found: Vec<&str> = named.iter().map(|h| h.memory.content.as_str()).collect();
                if found != want {
                    wrong.push(format!("{text:?} named {found:?}, not {want:?}"));
                }
                if beside.iter().map(|h| h.memory.content.as_str()).collect::<Vec<_>>() != ["t5"] {
                    wrong.push(format!("the search beside {text:?} found {} records", beside.len()));
                }
                let alone = store.search_many(&[probe(text, denied, limit)]).await?;
                if alone.len() != 1 || alone[0].iter().map(|h| h.memory.content.as_str()).collect::<Vec<_>>() != want {
                    wrong.push(format!("{text:?} alone named other terms"));
                }
            }
            for terms in [true, false] {
                for (current_only, limit, want) in [(true, 1, &["zed now"][..]), (true, 9, &["zed now"][..]), (false, 9, &["zed now", "zed then"][..])] {
                    let past = SearchQuery { as_of: Some(chrono::Utc::now()), terms, current_only, text: " zed ".into(), ..probe("", &[], limit) };
                    let got = store.search_many(&[past]).await?;
                    let mut found: Vec<&str> = got.iter().flatten().map(|h| h.memory.content.as_str()).collect();
                    found.sort_unstable();
                    if found != want {
                        wrong.push(format!("as of a time in the past (terms {terms}, current_only {current_only}, limit {limit}): {found:?}, not {want:?}"));
                    }
                }
            }
            Ok(unless(wrong.is_empty(), || wrong.join("; ")))
        }
        .await,
    );
    r.outcome(
        "template_installs",
        "a template command is one transaction: its policy version (stored, approved and activated), its suites, its install rows and its audit events are written together and read back whole; each of its conditions (the tenant's active install, its last policy activation, by its id as well as its version, so that a version left and activated again is not the one a command read, each suite it names, and the whole set of suites the regression gate replayed, to which none was added, in which none was changed and from which none was removed, the empty set included) refuses it by itself, as a conflict that leaves every table as it was; so do a row in another state than the change names, a policy version number that is taken, and a second active install whatever the caller asked for, each after the other writes of the transaction were made; a rollback activates the earlier policy again and moves the active install; the list is the newest rows and the active one; none of it reads or writes another tenant's rows; and the policy is the tenant-wide one, not a layer's under it, while the active versions of all layers are a condition when the commit names them",
        async {
            use chrono::SubsecRound;
            use memhouse_core::eval::{StoredSuite, Suite};
            use memhouse_core::intake::AuditEntry;
            use memhouse_core::template_install::*;
            use InstallStatus::*;
            let other = format!("{tenant}-other");
            let o = other.as_str();
            let audit = |action: &str, version: &str| AuditEntry {
                actor: "conformance".into(),
                action: action.into(),
                subject: None,
                memory_id: None,
                detail: serde_json::json!({ "template": "kit-tpl", "version": version }),
            };
            let package = memhouse_core::template_pkg::Package::from_files(
                [
                    ("template.yaml", "name: kit-tpl\nversion: 1.0.0\ntitle: Kit ☂\nsubject_hint: \"kit:<id>\"\ndefault_subject: \"kit:none\"\nredact: [secret, card]\nrecency_weight: 0.05\ntags: [a, b]\n"),
                    ("guidance.md", "Kit guidance ☂.\n"),
                    ("suites/s.yaml", "name: s\nconversations:\n  - id: c1\n    sessions:\n      - turns:\n          - { say: \"The kit is blue\", expect: commit, key: colour }\n        ask:\n          - { q: \"Which colour is the kit?\", key: colour }\n"),
                ]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.as_bytes().to_vec()))
                .collect(),
            )?;
            let row = |of: &str, version: &str, at_secs: i64, replaces: Option<Uuid>, status: InstallStatus| TemplateInstall {
                id: Uuid::new_v4(),
                tenant: of.to_string(),
                name: "kit-tpl".into(),
                version: version.into(),
                digest: package.digest(),
                signer: SIGNER_UNSIGNED.into(),
                policy_version: Some(3),
                policy_prior: None,
                suites: package.suites().to_vec(),
                settings: package.manifest.clone(),
                guidance: package.guidance().to_string(),
                status,
                installed_by: "conformance".into(),
                installed_at: (chrono::Utc::now() + chrono::Duration::seconds(at_secs)).trunc_subsecs(6),
                replaces,
            };
            // A suite under `name` whose content, and so whose hash, depends on `k`.
            let suite = |of: &str, name: &str, k: usize| {
                let suite = Suite { name: name.into(), k, ..package.suites()[0].clone() };
                StoredSuite { tenant: of.to_string(), name: name.into(), hash: suite.hash(), suite, created_by: "conformance".into(), created_at: chrono::Utc::now().trunc_subsecs(6) }
            };
            let propose = |version: u32| PolicyWrite::Propose {
                version,
                name: format!("kit-policy-{version}"),
                spec: serde_json::json!({ "name": format!("kit-policy-{version}"), "kit": version }),
                spec_hash: format!("kit-hash-{version}"),
                note: Some("conformance".into()),
                compiled: format!("policy-v{version}-kit"),
            };
            let conflict = |r: anyhow::Result<()>| r.err().is_some_and(|e| memhouse_core::error::coded(&e) == Some(memhouse_core::error::ErrorCode::Conflict));
            let store_ref = &store;
            let status = |id: Uuid| async move { anyhow::Ok(store_ref.template_install_get(t, id).await?.map(|i| i.status)) };
            // Everything a template command can write for a tenant, as one comparable value.
            let snap = |of: String| async move {
                let installs: Vec<(Uuid, InstallStatus)> = store_ref.template_installs(&of, 1000).await?.into_iter().map(|i| (i.id, i.status)).collect();
                let specs: Vec<(u32, String)> = store_ref.policy_specs(&of).await?.into_iter().map(|s| (s.version, s.status.as_str().to_string())).collect();
                let history: Vec<(Option<u32>, String)> = store_ref.policy_history(&of, 1000).await?.into_iter().map(|a| (a.version, a.action)).collect();
                let suites: Vec<(String, String)> = store_ref.eval_suites(&of).await?.into_iter().map(|s| (s.name, s.hash)).collect();
                let events = store_ref.audit_log(&of, 100_000).await?.len();
                // The active version of every layer, the team and agent layers included.
                let layers: Vec<u32> = store_ref.policy_active_layers_at(&of).await?.into_iter().map(|(_, s)| s.version).collect();
                anyhow::Ok((installs, specs, history, suites, events, layers))
            };
            let active_policy = |of: String| async move { anyhow::Ok(store_ref.policy_active(&of).await?.map(|s| s.version)) };
            // The tenant's last activation, as a command reads it for its `if_policy`.
            let base = |of: String| async move { anyhow::Ok(PolicyBase::of(store_ref.policy_history(&of, 1).await?.first())) };

            // 1. A first install: the policy, the suite, the row and two audit events, together.
            let a = row(t, "1.0.0", 0, None, Active);
            let s1 = suite(t, "kit-tpl.s", 5);
            let first = TemplateCommit {
                if_suites: vec![(s1.name.clone(), None)],
                policy: Some(propose(1)),
                suites_put: vec![s1.clone()],
                insert: Some(a.clone()),
                audit: vec![audit("policy.approve", "1.0.0"), audit("template.install", "1.0.0")],
                ..TemplateCommit::new(t, "conformance")
            };
            store.template_commit(&first).await?;
            let spec1 = store.policy_spec(t, 1).await?;
            let whole = store.template_install_active(t).await?.as_ref() == Some(&a)
                && store.template_install_get(t, a.id).await?.as_ref() == Some(&a)
                && spec1.as_ref().is_some_and(|s| s.status.as_str() == "approved" && s.proposed_by == "conformance" && s.approved_by.as_deref() == Some("conformance") && s.spec_hash == "kit-hash-1")
                && active_policy(tenant.clone()).await? == Some(1)
                && store.policy_history(t, 10).await?.iter().map(|h| (h.version, h.action.as_str(), h.compiled.as_str())).collect::<Vec<_>>() == [(Some(1), "approve", "policy-v1-kit")]
                && store.eval_suites(t).await?.iter().map(|s| (s.name.as_str(), s.hash.as_str())).collect::<Vec<_>>() == [("kit-tpl.s", s1.hash.as_str())]
                && store.audit_find(t, "template.install", "version", "1.0.0").await?
                && store.audit_find(t, "policy.approve", "version", "1.0.0").await?;

            // 2. Each condition by itself. The commit writes one suite under a free name and
            // one audit event, and nothing an index or a row's state could refuse: only the
            // condition under test can, so an adapter that drops it writes the suite.
            let probe = suite(t, "kit-tpl.probe", 5);
            let base1 = base(tenant.clone()).await?;
            let gated = |suites: &[(&str, &str)]| Some(suites.iter().map(|(n, h)| (n.to_string(), h.to_string())).collect::<Vec<_>>());
            // The regression gate's replay of the change: stored as a failed gate's, and marked
            // passed by the commit, only if it is written.
            let replay = |suite: &StoredSuite| memhouse_core::eval::EvalRun {
                id: Uuid::new_v4(),
                tenant: tenant.clone(),
                suite: suite.name.clone(),
                suite_hash: suite.hash.clone(),
                policy_version: "policy-kit".into(),
                fingerprint: Default::default(),
                trigger: memhouse_core::eval::EvalTrigger::PolicyChange,
                counts: Default::default(),
                metrics: Default::default(),
                per_conversation: vec![],
                outcomes: vec![],
                took_ms: 1.0,
                created_at: chrono::Utc::now(),
                gate_passed: Some(false),
            };
            let passed = |id: Uuid| async move { anyhow::Ok(store_ref.eval_runs(t, None, 50).await?.iter().any(|r| r.id == id && r.gate_passed == Some(true))) };
            let (replayed, not_replayed) = (replay(&s1), replay(&s1));
            for r in [&replayed, &not_replayed] {
                store.eval_run_put(r).await?;
            }
            let right = TemplateCommit {
                gate_replays: vec![replayed.id],
                if_active: Some(a.id),
                if_policy: base1,
                if_suites: vec![(probe.name.clone(), None), (s1.name.clone(), Some(s1.hash.clone()))],
                if_gate_suites: gated(&[(&s1.name, &s1.hash)]),
                suites_put: vec![probe.clone()],
                audit: vec![audit("kit.probe", "probe")],
                ..TemplateCommit::new(t, "conformance")
            };
            let before = snap(tenant.clone()).await?;
            let mut held = vec![];
            for (what, wrong) in [
                ("the active install: none expected", TemplateCommit { if_active: None, ..right.clone() }),
                ("the active install: another expected", TemplateCommit { if_active: Some(Uuid::new_v4()), ..right.clone() }),
                ("the active policy: the default expected", TemplateCommit { if_policy: None, ..right.clone() }),
                ("the active policy: another version expected", TemplateCommit { if_policy: base1.map(|b| PolicyBase { version: Some(2), ..b }), ..right.clone() }),
                ("the active policy: an earlier activation of the same version expected", TemplateCommit { if_policy: base1.map(|b| PolicyBase { activation: b.activation - 1, ..b }), ..right.clone() }),
                ("the active policy: a later activation of the same version expected", TemplateCommit { if_policy: base1.map(|b| PolicyBase { activation: b.activation + 1, ..b }), ..right.clone() }),
                ("the gate's suites: one was registered since (none expected)", TemplateCommit { if_gate_suites: gated(&[]), ..right.clone() }),
                ("the gate's suites: one was changed since", TemplateCommit { if_gate_suites: gated(&[(&s1.name, &probe.hash)]), ..right.clone() }),
                ("the gate's suites: one was removed since", TemplateCommit { if_gate_suites: gated(&[(&s1.name, &s1.hash), (&probe.name, &probe.hash)]), ..right.clone() }),
                ("the gate's suites: one was removed and another registered since", TemplateCommit { if_gate_suites: gated(&[(&probe.name, &s1.hash)]), ..right.clone() }),
                ("a suite: none expected where one is", TemplateCommit { if_suites: vec![(probe.name.clone(), None), (s1.name.clone(), None)], ..right.clone() }),
                ("a suite: another content expected", TemplateCommit { if_suites: vec![(probe.name.clone(), None), (s1.name.clone(), Some(probe.hash.clone()))], ..right.clone() }),
                ("a suite: one expected where none is", TemplateCommit { if_suites: vec![(probe.name.clone(), Some(probe.hash.clone()))], ..right.clone() }),
            ] {
                let refused = conflict(store.template_commit(&wrong).await);
                if !refused || snap(tenant.clone()).await? != before || passed(replayed.id).await? {
                    held.push(what);
                }
            }
            // With every condition right the same commit is written: nothing else refused it.
            store.template_commit(&right).await?;
            let probed = passed(replayed.id).await? && !passed(not_replayed.id).await? && store.eval_suites(t).await?.iter().any(|s| s.name == probe.name) && store.audit_find(t, "kit.probe", "version", "probe").await?;
            // And a suite is removed under the condition of what it is.
            let unprobe = TemplateCommit {
                if_active: Some(a.id),
                if_policy: base1,
                // (In another order than the store lists them: a set is compared.)
                if_gate_suites: gated(&[(&s1.name, &s1.hash), (&probe.name, &probe.hash)]),
                if_suites: vec![(probe.name.clone(), Some(probe.hash.clone()))],
                suites_delete: vec![probe.name.clone()],
                ..TemplateCommit::new(t, "conformance")
            };
            store.template_commit(&unprobe).await?;
            let conditions = held.is_empty() && probed && !store.eval_suites(t).await?.iter().any(|s| s.name == probe.name);

            // 3. A suite the tenant registered itself since (the ordinary write, outside any
            // template command) is not what the command read: refused, and the suite stays.
            let mine = suite(t, "kit-tpl.s", 9);
            store.eval_suite_put(&mine).await?;
            let b = TemplateInstall { policy_version: Some(2), policy_prior: Some(1), ..row(t, "1.1.0", 1, Some(a.id), Active) };
            let s1b = suite(t, "kit-tpl.s", 6);
            let upgrade = |suite_now: &str| TemplateCommit {
                if_active: Some(a.id),
                if_policy: base1,
                if_suites: vec![(s1.name.clone(), Some(suite_now.to_string()))],
                policy: Some(propose(2)),
                suites_put: vec![s1b.clone()],
                retire: Some((a.id, Superseded)),
                insert: Some(b.clone()),
                audit: vec![audit("template.upgrade", "1.1.0")],
                ..TemplateCommit::new(t, "conformance")
            };
            let before = snap(tenant.clone()).await?;
            // (A whole upgrade that fails on the last of its conditions.)
            let stale = store.template_commit(&upgrade(&s1.hash)).await;
            let owned = conflict(stale) && snap(tenant.clone()).await? == before && before.3 == [("kit-tpl.s".to_string(), mine.hash.clone())];

            // 4. The upgrade, from what the tenant has now.
            store.template_commit(&upgrade(&mine.hash)).await?;
            let listed: Vec<Uuid> = store.template_installs(t, 10).await?.iter().map(|i| i.id).collect();
            let upgraded = store.template_install_active(t).await?.as_ref() == Some(&b)
                && status(a.id).await? == Some(Superseded)
                && listed == [b.id, a.id]
                && store.template_installs(t, 1).await?.iter().map(|i| i.id).collect::<Vec<_>>() == [b.id]
                && active_policy(tenant.clone()).await? == Some(2)
                && store.eval_suites(t).await?.iter().map(|s| s.hash.clone()).collect::<Vec<_>>() == [s1b.hash.clone()]
                && store.audit_find(t, "template.upgrade", "version", "1.1.0").await?;

            // 5. Refused after its other writes were made: all of them are taken back. Each
            // commit has every condition right, a policy version to store, a suite to
            // replace and one to register, and an audit event; what refuses it is its last
            // write, or the policy's number.
            let s2 = suite(t, "kit-tpl.s2", 5);
            let c = row(t, "1.2.0", 2, Some(b.id), Active);
            let base2 = base(tenant.clone()).await?;
            let full = TemplateCommit {
                if_active: Some(b.id),
                if_policy: base2,
                if_suites: vec![(s1.name.clone(), Some(s1b.hash.clone())), (s2.name.clone(), None)],
                policy: Some(propose(3)),
                suites_put: vec![suite(t, "kit-tpl.s", 7), s2.clone()],
                audit: vec![audit("template.upgrade", "1.2.0")],
                ..TemplateCommit::new(t, "conformance")
            };
            let before = snap(tenant.clone()).await?;
            let mut kept = vec![];
            for (what, bad) in [
                // The tenant would have two active installs: nothing is retired.
                ("a second active install by an insert", TemplateCommit { insert: Some(c.clone()), ..full.clone() }),
                ("a second active install by a revival", TemplateCommit { revive: Some(a.id), ..full.clone() }),
                ("the retirement of an install that is not the active one", TemplateCommit { retire: Some((a.id, RolledBack)), insert: Some(c.clone()), ..full.clone() }),
                ("the revival of an install that is not superseded", TemplateCommit { retire: Some((b.id, RolledBack)), revive: Some(Uuid::new_v4()), ..full.clone() }),
                ("a policy version number that is not the tenant's next", TemplateCommit { policy: Some(propose(5)), retire: Some((b.id, Superseded)), insert: Some(c.clone()), ..full.clone() }),
            ] {
                let refused = conflict(store.template_commit(&bad).await);
                if !refused || snap(tenant.clone()).await? != before {
                    kept.push(what);
                }
            }
            // A version that is not approved is not activated (POL-03), in this transaction
            // as anywhere: an error, with nothing written.
            let proposed = store.policy_propose(t, "kit-proposed", &serde_json::json!({ "name": "kit-proposed" }), "kit-hash-p", "conformance", None).await?;
            let before_unapproved = snap(tenant.clone()).await?;
            let unapproved = TemplateCommit {
                if_active: Some(b.id),
                if_policy: base2,
                policy: Some(PolicyWrite::Activate { version: Some(proposed.version), compiled: "policy-kit".into() }),
                retire: Some((b.id, RolledBack)),
                revive: Some(a.id),
                audit: vec![audit("template.rollback", "9.9.9")],
                ..TemplateCommit::new(t, "conformance")
            };
            let atomic = kept.is_empty() && store.template_commit(&unapproved).await.is_err() && snap(tenant.clone()).await? == before_unapproved;

            // 6. Another tenant, while this one has an active install, a policy and a suite:
            // it reads none of them, its conditions are judged on its own rows, and its
            // writes reach its own rows only.
            let mine_now = snap(tenant.clone()).await?;
            let unseen = store.template_install_active(o).await?.is_none()
                && store.template_installs(o, 10).await?.is_empty()
                && store.template_install_get(o, b.id).await?.is_none()
                && active_policy(other.clone()).await?.is_none();
            let theirs = row(o, "1.0.0", 5, None, Active);
            let their_suite = suite(o, "kit-tpl.s", 5);
            let their_first = TemplateCommit {
                if_suites: vec![(their_suite.name.clone(), None)],
                // The empty set is a set: the other tenant has no suite, whatever this one has.
                if_gate_suites: gated(&[]),
                policy: Some(propose(1)),
                suites_put: vec![their_suite.clone()],
                insert: Some(theirs.clone()),
                audit: vec![audit("template.install", "other")],
                ..TemplateCommit::new(o, "conformance")
            };
            // This tenant's active install, policy version and suite are not the other's.
            let borrowed = [
                TemplateCommit { if_active: Some(b.id), ..their_first.clone() },
                TemplateCommit { if_policy: base2, ..their_first.clone() },
                TemplateCommit { if_gate_suites: gated(&[(&s1b.name, &s1b.hash)]), ..their_first.clone() },
                TemplateCommit { if_suites: vec![(their_suite.name.clone(), Some(s1b.hash.clone()))], ..their_first.clone() },
            ];
            let mut not_borrowed = true;
            for wrong in &borrowed {
                not_borrowed &= conflict(store.template_commit(wrong).await) && store.template_installs(o, 10).await?.is_empty();
            }
            // With this tenant's rows there, the other's first install is a first install.
            store.template_commit(&their_first).await?;
            let own = store.template_install_active(o).await?.as_ref() == Some(&theirs) && active_policy(other.clone()).await? == Some(1);
            let their_base = base(other.clone()).await?;
            // And it cannot retire, revive or register for this tenant.
            let reach = [
                TemplateCommit { if_active: Some(theirs.id), if_policy: their_base, retire: Some((b.id, RolledBack)), ..TemplateCommit::new(o, "conformance") },
                TemplateCommit { if_active: Some(theirs.id), if_policy: their_base, retire: Some((theirs.id, RolledBack)), revive: Some(a.id), ..TemplateCommit::new(o, "conformance") },
                TemplateCommit { if_active: Some(theirs.id), if_policy: their_base, suites_put: vec![suite(t, "kit-tpl.reach", 5)], ..TemplateCommit::new(o, "conformance") },
            ];
            let mut no_reach = true;
            for wrong in &reach {
                no_reach &= store.template_commit(wrong).await.is_err();
            }
            let bound = unseen && not_borrowed && own && no_reach && snap(tenant.clone()).await? == mine_now && store.template_install_active(o).await?.as_ref() == Some(&theirs);

            // 7. A rollback: the earlier policy is activated again, the install is taken back
            // and the one it replaced is active, the suite goes back.
            let back = TemplateCommit {
                if_active: Some(b.id),
                if_policy: base2,
                if_suites: vec![(s1.name.clone(), Some(s1b.hash.clone()))],
                policy: Some(PolicyWrite::Activate { version: Some(1), compiled: "policy-v1-kit".into() }),
                suites_put: vec![s1.clone()],
                retire: Some((b.id, RolledBack)),
                revive: Some(a.id),
                audit: vec![audit("template.rollback", "1.1.0")],
                ..TemplateCommit::new(t, "conformance")
            };
            store.template_commit(&back).await?;
            let last = store.policy_history(t, 1).await?;
            let rolled = store.template_install_active(t).await?.map(|i| i.id) == Some(a.id)
                && status(b.id).await? == Some(RolledBack)
                && active_policy(tenant.clone()).await? == Some(1)
                && last.first().map(|h| (h.version, h.action.as_str())) == Some((Some(1), "rollback"))
                && store.eval_suites(t).await?.iter().map(|s| s.hash.clone()).collect::<Vec<_>>() == [s1.hash.clone()]
                && store.audit_find(t, "template.rollback", "version", "1.1.0").await?;
            // An ordinary approval under what the regression gate read (`GateInputs`): refused
            // with nothing written while the suites or the last activation are not that, the
            // empty set included, and written once they are.
            let v3 = store.policy_propose(t, "kit-policy-3", &serde_json::json!({ "name": "kit-policy-3" }), "kit-hash-3", "conformance", None).await?.version;
            let inputs = |suites: &[(&str, &str)], compared_with| memhouse_core::policy::GateInputs { suites: gated(suites).unwrap_or_default(), compared_with, replays: vec![not_replayed.id] };
            let now3 = base(tenant.clone()).await?;
            let before3 = snap(tenant.clone()).await?;
            let mut approval = true;
            for wrong in [
                inputs(&[], None),
                inputs(&[(&s1.name, &probe.hash)], Some(now3)),
                inputs(&[(&s1.name, &s1.hash), (&probe.name, &probe.hash)], Some(now3)),
                inputs(&[(&s1.name, &s1.hash)], Some(None)),
                // Version 1 is active, by a later activation than this one.
                inputs(&[(&s1.name, &s1.hash)], Some(base1)),
            ] {
                approval &= conflict(store.policy_approve(t, v3, "conformance", "policy-v3-kit", Some(&wrong)).await.map(drop)) && snap(tenant.clone()).await? == before3 && !passed(not_replayed.id).await?;
            }
            approval &= store.policy_approve(t, v3, "conformance", "policy-v3-kit", Some(&inputs(&[(&s1.name, &s1.hash)], Some(now3)))).await?
                && active_policy(tenant.clone()).await? == Some(v3)
                && passed(not_replayed.id).await?;
            // The rest goes on from version 1, as the rollback left it.
            store.policy_activate(t, Some(1), "policy-v1-kit", "rollback", "conformance").await?;
            // Version 1 is active again, by another activation than the first one: a commit
            // that read the first one (its policy was compared with version 1 before version
            // 2 came and went) is refused, and one that read this one is written.
            let base3 = base(tenant.clone()).await?;
            let before_stale = snap(tenant.clone()).await?;
            let stale = TemplateCommit { if_active: Some(a.id), if_policy: base1, audit: vec![audit("kit.probe", "stale")], ..TemplateCommit::new(t, "conformance") };
            let returned = base1.map(|b| b.version) == base3.map(|b| b.version)
                && base1 != base3
                && conflict(store.template_commit(&stale).await)
                && snap(tenant.clone()).await? == before_stale
                && !store.audit_find(t, "kit.probe", "version", "stale").await?;
            // To the default policy, with no template left.
            let none = TemplateCommit {
                if_active: Some(a.id),
                if_policy: base3,
                if_suites: vec![(s1.name.clone(), Some(s1.hash.clone()))],
                policy: Some(PolicyWrite::Activate { version: None, compiled: "gov-kit".into() }),
                suites_delete: vec![s1.name.clone()],
                retire: Some((a.id, RolledBack)),
                ..TemplateCommit::new(t, "conformance")
            };
            store.template_commit(&none).await?;
            let emptied = store.template_install_active(t).await?.is_none() && active_policy(tenant.clone()).await?.is_none() && store.eval_suites(t).await?.is_empty();

            // 8. The list: the newest rows, and the active one however old it is.
            let d = row(t, "2.0.0", 6, None, Active);
            // (The default policy runs by an activation, which is not the same as no activation.)
            let base4 = base(tenant.clone()).await?;
            store.template_commit(&TemplateCommit { if_policy: base4, insert: Some(d.clone()), audit: vec![audit("template.install", "2.0.0")], ..TemplateCommit::new(t, "conformance") }).await?;
            for n in 0..3 {
                let later = row(t, &format!("2.{n}.1"), 10 + n, Some(d.id), RolledBack);
                store.template_commit(&TemplateCommit { if_active: Some(d.id), if_policy: base4, insert: Some(later), ..TemplateCommit::new(t, "conformance") }).await?;
            }
            let newest = store.template_installs(t, 2).await?;
            let list = newest.len() == 3
                && newest[..2].iter().all(|i| i.status == RolledBack && i.version.ends_with(".1"))
                && newest[2] == d
                && store.template_installs(t, 100).await?.len() == 6;

            // 9. Layers (POL-06). A template's policy is the tenant-wide one, the org layer:
            use memhouse_core::policy::{LayerChange, PolicyCommit};
            // the active version of a team layer is not the tenant's active policy version,
            // and is a condition of its own, judged only when the commit names it.
            let team = store.policy_propose(t, "kit-team", &serde_json::json!({ "name": "kit-team", "scope": { "team": "kit" } }), "kit-hash-t", "conformance", None).await?;
            store.policy_commit(&PolicyCommit::new(t, "team:kit", LayerChange::Approve { version: team.version }, "conformance", "policy-kit-team")).await?;
            let flag = suite(t, "kit-tpl.layers", 5);
            let team_base = PolicyBase::of(store.policy_history_in(t, "team:kit", 1).await?.first());
            let team_at = team_base.ok_or_else(|| anyhow::anyhow!("the team layer's activation is not in its history"))?;
            // The tenant-wide policy is one of the active layers, unless the default runs.
            let layers_at = |mut under: Vec<(String, PolicyBase)>| {
                under.extend(base4.filter(|b| b.version.is_some()).map(|b| (String::new(), b)));
                under
            };
            let layered = TemplateCommit {
                if_active: Some(d.id),
                // The team layer's activation is the newest of the tenant's, and is not the
                // tenant-wide policy's last one.
                if_policy: base4,
                // Every active layer by its last activation, id and version.
                if_layers: Some(layers_at(vec![("team:kit".to_string(), team_at)])),
                if_suites: vec![(flag.name.clone(), None)],
                suites_put: vec![flag.clone()],
                audit: vec![audit("kit.probe", "layers")],
                ..TemplateCommit::new(t, "conformance")
            };
            let before = snap(tenant.clone()).await?;
            let mut layers_held = vec![];
            for (what, wrong) in [
                ("the layers: none expected where a team layer is active", TemplateCommit { if_layers: Some(layers_at(vec![])), ..layered.clone() }),
                (
                    "the layers: another version of the team layer expected",
                    TemplateCommit { if_layers: Some(layers_at(vec![("team:kit".to_string(), PolicyBase { version: Some(team.version + 1), ..team_at })])), ..layered.clone() },
                ),
                (
                    "the layers: an earlier activation of the team layer's version expected",
                    TemplateCommit { if_layers: Some(layers_at(vec![("team:kit".to_string(), PolicyBase { activation: team_at.activation - 1, ..team_at })])), ..layered.clone() },
                ),
                ("the layers: one more layer expected", TemplateCommit { if_layers: Some(layers_at(vec![("agent:kit".to_string(), team_at), ("team:kit".to_string(), team_at)])), ..layered.clone() }),
                ("the active policy: the team layer's version is not the tenant-wide policy's", TemplateCommit { if_policy: base4.map(|b| PolicyBase { version: Some(team.version), ..b }), ..layered.clone() }),
                ("the active policy: the team layer's activation is not the tenant-wide policy's", TemplateCommit { if_policy: team_base, ..layered.clone() }),
            ] {
                let refused = conflict(store.template_commit(&wrong).await);
                if !refused || snap(tenant.clone()).await? != before {
                    layers_held.push(what);
                }
            }
            store.template_commit(&layered).await?;
            // A template's policy version is activated as the tenant-wide one: the team layer
            // keeps its own.
            let next = team.version + 1;
            let org_only = TemplateCommit {
                if_active: Some(d.id),
                if_policy: base4,
                // Not named: the layers are not looked at.
                if_layers: None,
                policy: Some(propose(next)),
                ..TemplateCommit::new(t, "conformance")
            };
            store.template_commit(&org_only).await?;
            let layers = layers_held.is_empty()
                && team_base.is_some_and(|b| base4.is_some_and(|o| b.activation > o.activation))
                && store.eval_suites(t).await?.iter().any(|s| s.name == flag.name)
                && store.policy_spec(t, next).await?.is_some_and(|s| s.status.as_str() == "approved")
                && active_policy(tenant.clone()).await? == Some(next)
                && store.policy_history_in(t, "", 1).await?.first().and_then(|h| h.version) == Some(next)
                && store.policy_history_in(t, "team:kit", 10).await?.iter().map(|h| h.version).collect::<Vec<_>>() == [Some(team.version)];

            let _ = e.forget_by(ForgetRequest { tenant: Some(other.clone()), all: true, confirm: Some(other.clone()), actor: Some("conformance".into()), ..Default::default() }).await;
            Ok(unless(whole && conditions && owned && upgraded && atomic && bound && rolled && approval && returned && emptied && list && layers, || {
                format!(
                    "written and read back whole (row, policy version approved and active, suite, audit events): {whole}; conditions that did not refuse the commit by themselves, or let it write: {held:?} (the commit written once they hold, and a suite removed under its condition: {conditions}); a suite registered since refuses the commit and stays: {owned}; an upgrade supersedes, activates and lists newest first: {upgraded} ({listed:?}); refusals after other writes that left something behind: {kept:?} (with a version that is not approved: {atomic}); another tenant reads nothing, borrows no condition, installs its own and reaches no row of this one: {bound} (unseen {unseen}, not borrowed {not_borrowed}, own {own}, no reach {no_reach}); rolled back to the earlier policy: {rolled}; an ordinary approval is refused while the suites or the activation are not what its gate read, and written once they are: {approval}; a commit that read the first activation of a version that is active again is refused: {returned}; rolled back to the default with nothing left: {emptied}; the list holds the newest rows and the active one: {list}; layer conditions that did not refuse the commit by themselves: {layers_held:?} (the policy activated as the tenant-wide one only: {layers})"
                )
            }))
        }
        .await,
    );
    r.outcome(
        "eval_reference_is_not_of_a_layered_policy",
        "the reference of a gate (`eval_reference`) is never a replay under a policy merged for a team or an agent (its version starts with `layers-`), whatever that replay's gate decided",
        async {
            use memhouse_core::eval::{EvalRun, EvalTrigger};
            let er = format!("{tenant}-evalref");
            let t = er.as_str();
            let now = chrono::Utc::now();
            let run = |policy: &str, age: i64, gate: Option<bool>| EvalRun {
                id: Uuid::now_v7(),
                tenant: er.clone(),
                suite: "kit-ref".into(),
                suite_hash: "h1".into(),
                policy_version: policy.into(),
                fingerprint: Default::default(),
                trigger: EvalTrigger::PolicyChange,
                counts: Default::default(),
                metrics: Default::default(),
                per_conversation: vec![],
                outcomes: vec![],
                took_ms: 1.0,
                created_at: now - chrono::Duration::minutes(age),
                gate_passed: gate,
            };
            let reference = || async { anyhow::Ok(store.eval_reference(t, "kit-ref", "h1", 0).await?.map(|r| r.id)) };
            store.eval_run_put(&run("layers-kit", 50, Some(true))).await?;
            let alone = reference().await?.is_none();
            let org = run("policy-kit", 40, None);
            store.eval_run_put(&org).await?;
            store.eval_run_put(&run("layers-kit", 30, Some(true))).await?;
            store.eval_run_put(&run("layers-kit", 20, None)).await?;
            let hidden = reference().await? == Some(org.id);
            let _ = e.forget_by(ForgetRequest { tenant: Some(er.clone()), all: true, confirm: Some(er.clone()), actor: Some("conformance".into()), ..Default::default() }).await;
            Ok(unless(alone && hidden, || format!("no reference while only a layered replay is stored: {alone}; newer layered replays do not hide the tenant's own: {hidden}")))
        }
        .await,
    );
    r.outcome(
        "policy_commits",
        "a policy proposal is stored together with its audit events, each carrying the number the version was given, and one made from an active version only while that version is active in its layer (a conflict that leaves every table as it was); an approval or a rollback is one transaction (`policy_commit`) that writes the approval, the activation and every audit event together; each of its conditions refuses it by itself, as a conflict that leaves every table as it was: the layer's last activation (by its id as well as its version, so a rollback prepared before another one is not written over it), the last activation of every layer that has a version active, the tenant-wide one included (id and version too, so a layer left and activated again is not the layer a check read), and, for an agent's layer, the agent's team read again inside the transaction, in its one trimmed form; a version is approved and activated only in the layer its spec is for; an approval of a version that is not `proposed` answers false and an activation of one that is not approved is an error, each with nothing written, its audit events included",
        async {
            use memhouse_core::error::{coded, ErrorCode};
            use memhouse_core::intake::AuditEntry;
            use memhouse_core::policy::{LayerChange, PolicyCommit, PolicyProposal};
            use memhouse_core::template_install::PolicyBase;
            let pol = format!("{tenant}-pol");
            let p = pol.as_str();
            let event = |action: &str| AuditEntry { actor: "conformance".into(), action: action.into(), subject: None, memory_id: None, detail: serde_json::json!({ "version": null, "kit": true }) };
            let proposal = |name: &str, team: Option<&str>, audit: Vec<AuditEntry>| PolicyProposal {
                tenant: pol.clone(),
                name: name.into(),
                spec: match team {
                    Some(team) => serde_json::json!({ "name": name, "scope": { "tenant": p, "team": team } }),
                    None => serde_json::json!({ "name": name, "scope": { "tenant": p } }),
                },
                spec_hash: format!("kit-hash-{name}"),
                by: "conformance".into(),
                note: None,
                if_active: None,
                audit,
            };
            let commit = |layer: &str, change: LayerChange| PolicyCommit {
                tenant: pol.clone(),
                layer: layer.into(),
                change,
                by: "conformance".into(),
                compiled: "policy-kit".into(),
                gate: None,
                if_last: None,
                if_layers: None,
                if_teams: vec![],
                audit: vec![],
            };
            let store_ref = &store;
            // Everything a policy command can write, as one comparable value.
            let snap = || async move {
                let specs: Vec<(u32, String)> = store_ref.policy_specs(p).await?.into_iter().map(|s| (s.version, s.status.as_str().to_string())).collect();
                let mut history = vec![];
                for layer in ["", "team:kit", "team:other"] {
                    history.push(store_ref.policy_history_in(p, layer, 1000).await?.into_iter().map(|a| (a.id, a.version, a.action)).collect::<Vec<_>>());
                }
                let events: Vec<String> = store_ref.audit_log(p, 100_000).await?.into_iter().map(|a| a.action).collect();
                anyhow::Ok((specs, history, events))
            };
            let events_of = |action: &'static str| async move {
                let mut all: Vec<_> = store_ref.audit_log(p, 100_000).await?.into_iter().filter(|a| a.action == action).collect();
                all.sort_by_key(|a| a.id);
                anyhow::Ok(all.into_iter().map(|a| a.detail).collect::<Vec<_>>())
            };
            let last = |layer: &'static str| async move { anyhow::Ok(PolicyBase::of(store_ref.policy_history_in(p, layer, 1).await?.first())) };
            let last_of = |layer: String| async move { anyhow::Ok(PolicyBase::of(store_ref.policy_history_in(p, &layer, 1).await?.first())) };
            let conflict = |r: &anyhow::Result<bool>| r.as_ref().err().is_some_and(|e| coded(e) == Some(ErrorCode::Conflict));

            // 1. A proposal and its audit events, numbered by the store.
            let org1 = store.policy_propose_commit(&proposal("kit-org-1", None, vec![event("kit.policy.propose"), event("kit.policy.note")])).await?;
            let numbered = |d: &[serde_json::Value], v: u32| d.len() == 1 && d[0]["version"] == serde_json::json!(v) && d[0]["kit"] == serde_json::json!(true);
            let proposed = org1.status.as_str() == "proposed" && numbered(&events_of("kit.policy.propose").await?, org1.version) && numbered(&events_of("kit.policy.note").await?, org1.version);

            // 2. An approval under its conditions: the approval, the activation and both audit
            // events. Then the same approval again: false, and nothing more.
            let first = PolicyCommit {
                if_last: Some(None),
                if_layers: Some(vec![]),
                audit: vec![event("kit.policy.gate"), event("kit.policy.approve")],
                ..commit("", LayerChange::Approve { version: org1.version })
            };
            let done = store.policy_commit(&first).await?;
            let after = snap().await?;
            let again = store.policy_commit(&PolicyCommit { if_last: None, if_layers: None, ..first.clone() }).await;
            let approved = done
                && store.policy_spec(p, org1.version).await?.is_some_and(|s| s.status.as_str() == "approved" && s.approved_by.as_deref() == Some("conformance"))
                && store.policy_active(p).await?.map(|s| s.version) == Some(org1.version)
                && events_of("kit.policy.gate").await?.len() == 1
                && events_of("kit.policy.approve").await?.len() == 1
                && matches!(again, Ok(false))
                && snap().await? == after;

            // 3. Each condition refuses by itself, as a conflict, with nothing written.
            // A proposal made from an active version is stored only while that one is active.
            let made_from = |layer: &str, version: Option<u32>| PolicyProposal { if_active: Some((layer.to_string(), version)), ..proposal("kit-team-1", Some("kit"), vec![event("kit.policy.propose")]) };
            let mut made_from_held = true;
            for (layer, version) in [("", None), ("", Some(org1.version + 1)), ("team:kit", Some(org1.version))] {
                let r = store.policy_propose_commit(&made_from(layer, version)).await;
                made_from_held &= r.err().is_some_and(|e| coded(&e) == Some(ErrorCode::Conflict)) && snap().await? == after;
            }
            store.policy_propose_commit(&made_from("", Some(org1.version))).await?;
            let team1 = store.policy_propose_commit(&made_from("team:kit", None)).await?;
            let org_base = last("").await?;
            let org_at = org_base.ok_or_else(|| anyhow::anyhow!("the approval's activation is not in the layer's history"))?;
            let right = PolicyCommit {
                if_last: Some(None),
                if_layers: Some(vec![(String::new(), org_at)]),
                audit: vec![event("kit.policy.approve")],
                ..commit("team:kit", LayerChange::Approve { version: team1.version })
            };
            let before = snap().await?;
            let mut held = vec![];
            for (what, wrong) in [
                ("the layers: none active expected where the tenant-wide policy is", PolicyCommit { if_layers: Some(vec![]), ..right.clone() }),
                (
                    "the layers: another version of the tenant-wide policy expected",
                    PolicyCommit { if_layers: Some(vec![(String::new(), PolicyBase { version: Some(org1.version + 1), ..org_at })]), ..right.clone() },
                ),
                (
                    "the layers: an earlier activation of the tenant-wide policy's version expected",
                    PolicyCommit { if_layers: Some(vec![(String::new(), PolicyBase { activation: org_at.activation - 1, ..org_at })]), ..right.clone() },
                ),
                (
                    "the layers: a later activation of the tenant-wide policy's version expected",
                    PolicyCommit { if_layers: Some(vec![(String::new(), PolicyBase { activation: org_at.activation + 1000, ..org_at })]), ..right.clone() },
                ),
                (
                    "the layers: one more layer expected",
                    PolicyCommit { if_layers: Some(vec![(String::new(), org_at), ("team:kit".to_string(), PolicyBase { activation: org_at.activation + 1, version: Some(team1.version) })]), ..right.clone() },
                ),
                ("the last activation: one expected in a layer that has none", PolicyCommit { if_last: Some(org_base), ..right.clone() }),
                (
                    "the last activation: another id expected for the tenant-wide policy",
                    PolicyCommit { if_last: Some(org_base.map(|b| PolicyBase { activation: b.activation + 1000, ..b })), ..commit("", LayerChange::Activate { version: None, action: "rollback".into() }) },
                ),
                (
                    "the last activation: another version expected for the tenant-wide policy",
                    PolicyCommit { if_last: Some(org_base.map(|b| PolicyBase { version: None, ..b })), ..commit("", LayerChange::Activate { version: None, action: "rollback".into() }) },
                ),
                ("the last activation: none expected where the tenant-wide policy has one", PolicyCommit { if_last: Some(None), ..commit("", LayerChange::Activate { version: None, action: "rollback".into() }) }),
            ] {
                let r = store.policy_commit(&wrong).await;
                if !conflict(&r) || snap().await? != before {
                    held.push(what);
                }
            }

            // 4. A version belongs to the layer its spec is for: approved or activated in
            // another one, it is an error, with nothing written.
            let mut misplaced = vec![];
            for (what, wrong) in [
                ("a team's spec approved as the tenant-wide policy", PolicyCommit { audit: vec![event("kit.policy.approve")], ..commit("", LayerChange::Approve { version: team1.version }) }),
                ("a team's spec approved in another team's layer", commit("team:other", LayerChange::Approve { version: team1.version })),
                ("the tenant-wide spec activated in a team's layer", PolicyCommit { audit: vec![event("kit.policy.rollback")], ..commit("team:kit", LayerChange::Activate { version: Some(org1.version), action: "rollback".into() }) }),
            ] {
                if store.policy_commit(&wrong).await.is_ok() || snap().await? != before {
                    misplaced.push(what);
                }
            }
            // The methods without conditions are the same operation.
            if store.policy_approve(p, team1.version, "conformance", "policy-kit", None).await.is_ok() || store.policy_activate(p, Some(team1.version), "policy-kit", "rollback", "conformance").await.is_ok() {
                misplaced.push("through the methods without conditions");
            }
            let placed = misplaced.is_empty() && snap().await? == before;

            // 5. With its conditions as the tenant is, the team's version is approved in its
            // layer, and the tenant-wide policy stays what it was.
            let team_done = store.policy_commit(&right).await?
                && store.policy_active(p).await?.map(|s| s.version) == Some(org1.version)
                && store.policy_history_in(p, "team:kit", 10).await?.iter().map(|a| a.version).collect::<Vec<_>>() == [Some(team1.version)]
                // Each active spec with the activation it is active by, from one read.
                && store.policy_active_layers_at(p).await?.into_iter().map(|(id, s)| (id, s.version)).collect::<Vec<_>>() == [(org_at.activation, org1.version), (last("team:kit").await?.map_or(0, |b| b.activation), team1.version)];

            // 5b. An agent's layer is held to the agent's team (`if_teams`): the store reads
            // the principal again inside the commit and compares the team in its one form
            // (trimmed; blank, absent, no such principal and a principal of another tenant
            // are all "no team"). Another team refuses the commit, as a conflict, with
            // nothing written; the team as it is lets it through.
            let bot = format!("agent:{p}-bot");
            let stranger = format!("agent:{p}-stranger");
            let mut principal = memhouse_core::identity::Principal::new(&bot, p, memhouse_core::identity::PrincipalKind::Agent, "conformance");
            // Stored with spaces around it: a principal's team is stored as given, and the
            // commit compares it trimmed.
            principal.team = Some(" kit ".into());
            store.principal_put(&principal).await?;
            let mut elsewhere = memhouse_core::identity::Principal::new(&stranger, &format!("{p}-elsewhere"), memhouse_core::identity::PrincipalKind::Agent, "conformance");
            elsewhere.team = Some("kit".into());
            store.principal_put(&elsewhere).await?;
            let agent_spec = |name: &str, agent: &str| PolicyProposal {
                spec: serde_json::json!({ "name": name, "scope": { "tenant": p, "agent": agent } }),
                ..proposal(name, None, vec![])
            };
            let bot1 = store.policy_propose_commit(&agent_spec("kit-bot-1", &bot)).await?;
            let stranger1 = store.policy_propose_commit(&agent_spec("kit-stranger-1", &stranger)).await?;
            let in_team = |team: Option<&str>| PolicyCommit {
                if_last: Some(None),
                if_teams: vec![(bot.clone(), team.map(str::to_string))],
                audit: vec![event("kit.policy.approve")],
                ..commit(&format!("agent:{bot}"), LayerChange::Approve { version: bot1.version })
            };
            let before = snap().await?;
            let mut team_held = vec![];
            for (what, wrong) in [
                ("another team expected", in_team(Some("other"))),
                ("no team expected where the principal has one", in_team(None)),
                ("a blank team expected where the principal has one", in_team(Some("  "))),
                (
                    "a team expected for a principal of another tenant",
                    PolicyCommit { if_teams: vec![(stranger.clone(), Some("kit".into()))], ..commit(&format!("agent:{stranger}"), LayerChange::Approve { version: stranger1.version }) },
                ),
                (
                    "a team expected for an id that is no principal",
                    PolicyCommit { if_teams: vec![(format!("agent:{p}-nobody"), Some("kit".into()))], ..commit(&format!("agent:{stranger}"), LayerChange::Approve { version: stranger1.version }) },
                ),
            ] {
                let r = store.policy_commit(&wrong).await;
                if !conflict(&r) || snap().await? != before {
                    team_held.push(what);
                }
            }
            // The team in its one form, and "no team" for a principal the tenant does not have.
            let team_right = store.policy_commit(&in_team(Some("kit"))).await?
                && store
                    .policy_commit(&PolicyCommit { if_teams: vec![(stranger.clone(), None)], ..commit(&format!("agent:{stranger}"), LayerChange::Approve { version: stranger1.version }) })
                    .await?;
            // The principal moves; a rollback prepared while it was in the first team is
            // refused, and one that read the new team is written.
            principal.team = Some("other".into());
            store.principal_put(&principal).await?;
            let moved_from = last_of(format!("agent:{bot}")).await?;
            let reset = |team: &str| PolicyCommit {
                if_last: Some(moved_from),
                if_teams: vec![(bot.clone(), Some(team.to_string()))],
                ..commit(&format!("agent:{bot}"), LayerChange::Activate { version: None, action: "rollback".into() })
            };
            let before = snap().await?;
            let stale_team = store.policy_commit(&reset("kit")).await;
            let moved = conflict(&stale_team) && stale_team.as_ref().err().is_some_and(|e| e.to_string().contains(&bot)) && snap().await? == before && store.policy_commit(&reset("other")).await?;
            // The same for an update of a principal (`principal_put_if`), where an id that is no
            // principal is told from one without a team.
            let read = |id: &str, team: Option<Option<&str>>| memhouse_core::policy::HeldTeam { principal: id.to_string(), team: team.map(|t| t.map(str::to_string)) };
            let renamed = memhouse_core::identity::Principal { name: Some("Renamed".into()), ..principal.clone() };
            let nobody = format!("agent:{p}-nobody");
            for (what, wrong) in [
                ("an update held to another team", vec![read(&bot, Some(Some("kit")))]),
                ("an update held to no team", vec![read(&bot, Some(None))]),
                ("an update held to the principal being new", vec![read(&bot, None)]),
                ("an update held to a principal that is not there", vec![read(&bot, Some(Some("other"))), read(&nobody, Some(None))]),
            ] {
                let r = store.principal_put_if(&renamed, &wrong).await;
                if !matches!(&r, Err(e) if memhouse_core::error::code_of(e) == memhouse_core::error::ErrorCode::Conflict) || store.principal_get(&bot).await?.is_none_or(|b| b.name.is_some()) {
                    team_held.push(what);
                }
            }
            store.principal_put_if(&renamed, &[read(&bot, Some(Some(" other "))), read(&nobody, None)]).await?;
            let updated = store.principal_get(&bot).await?.is_some_and(|b| b.name.as_deref() == Some("Renamed"));
            // Disabling writes that alone, and a change of credentials is written whole or not at
            // all, under the same condition (`principal_disable_if`, `credential_commit`).
            let (wrong, right) = ([read(&bot, Some(Some("kit")))], [read(&bot, Some(Some("other")))]);
            let at = Some(chrono::Utc::now());
            let was = store.principal_get(&bot).await?;
            let mut disabled = conflict(&store.principal_disable_if(p, &bot, at, &wrong).await)
                && store.principal_get(&bot).await? == was
                && store.principal_disable_if(p, &bot, at, &right).await?
                && !store.principal_disable_if(p, &nobody, at, &[]).await?
                && !store.principal_disable_if("kit-another-tenant", &bot, None, &[]).await?;
            let is = store.principal_get(&bot).await?;
            disabled &= is.as_ref().is_some_and(|b| b.disabled_at.is_some()) && is.map(|b| memhouse_core::identity::Principal { disabled_at: None, ..b }) == was;
            use memhouse_core::identity::{new_key, CredentialCommit};
            let (key, next) = (new_key(&bot, vec!["read".into()], None, "kit").0, new_key(&bot, vec!["read".into()], None, "kit").0);
            let create = |held| CredentialCommit { tenant: p, if_teams: held, put: Some(&key), end: None, audit: vec![event("kit.key.create")] };
            let rotate = |held| CredentialCommit { tenant: p, if_teams: held, put: Some(&next), end: Some((&key.id, at)), audit: vec![event("kit.key.rotate")] };
            let revoke = |held| CredentialCommit { tenant: p, if_teams: held, put: None, end: Some((&key.id, None)), audit: vec![event("kit.key.revoke")] };
            let mut credentials = conflict(&store.credential_commit(&create(&wrong)).await) && store.api_key_get(&key.id).await?.is_none();
            credentials &= store.credential_commit(&create(&right)).await?;
            credentials &= conflict(&store.credential_commit(&rotate(&wrong)).await) && conflict(&store.credential_commit(&revoke(&wrong)).await);
            credentials &= store.api_key_get(&key.id).await?.is_some_and(|k| k.expires_at.is_none() && k.revoked_at.is_none());
            credentials &= store.credential_commit(&revoke(&right)).await? && !store.credential_commit(&revoke(&right)).await?;
            // A key revoked meanwhile gets no successor.
            credentials &= !store.credential_commit(&rotate(&right)).await? && store.api_key_get(&next.id).await?.is_none();
            credentials &= events_of("kit.key.create").await?.len() == 1 && events_of("kit.key.revoke").await?.len() == 1 && events_of("kit.key.rotate").await?.is_empty();
            let team_kept = team_held.is_empty() && team_right && moved && updated && disabled && credentials;

            // 6. A version that is not approved is not activated (POL-03), and its audit
            // events are not written either: the refusal comes after the conditions held.
            let org2 = store.policy_propose_commit(&proposal("kit-org-2", None, vec![])).await?;
            let before = snap().await?;
            let unapproved = PolicyCommit {
                if_last: Some(last("").await?),
                audit: vec![event("kit.policy.rollback")],
                ..commit("", LayerChange::Activate { version: Some(org2.version), action: "rollback".into() })
            };
            let atomic = store.policy_commit(&unapproved).await.is_err() && snap().await? == before;

            // 7. A rollback is written over the activation it was prepared from, with its
            // audit event, and only over that one: the same rollback again (a second
            // operator's, or a retry that raced the first) is refused and reverses nothing.
            let from = last("").await?;
            let back = PolicyCommit { if_last: Some(from), audit: vec![event("kit.policy.rollback")], ..commit("", LayerChange::Activate { version: None, action: "rollback".into() }) };
            let rolled = store.policy_commit(&back).await? && store.policy_active(p).await?.is_none() && events_of("kit.policy.rollback").await?.len() == 1;
            let after = snap().await?;
            let forward = PolicyCommit { if_last: Some(from), ..commit("", LayerChange::Activate { version: Some(org1.version), action: "rollback".into() }) };
            let stale = [store.policy_commit(&back).await, store.policy_commit(&forward).await];
            let told = stale.iter().all(conflict) && stale[0].as_ref().err().is_some_and(|e| e.to_string().contains("the default policy is active now"));
            let once = rolled && told && snap().await? == after && last("").await?.is_some_and(|b| b.version.is_none() && from.is_some_and(|f| b.activation > f.activation));

            let _ = e.forget_by(ForgetRequest { tenant: Some(pol.clone()), all: true, confirm: Some(pol.clone()), actor: Some("conformance".into()), ..Default::default() }).await;
            Ok(unless(proposed && made_from_held && approved && held.is_empty() && placed && team_done && team_kept && atomic && once, || {
                format!(
                    "a proposal stored with its audit events, numbered: {proposed}, and one made from an active version only while it is active: {made_from_held}; an approval written whole under its conditions, and not twice: {approved}; conditions that did not refuse the commit by themselves, or let it write: {held:?}; versions written in a layer their spec is not for: {misplaced:?} (nothing written: {placed}); the team's version approved in its own layer only, and read with its activation: {team_done}; an agent's team that did not refuse the commit, or let it write: {team_held:?} (written under the team as it is: {team_right}; refused after a move, then written under the new team: {moved}; a principal disabled, and nothing else of it written: {disabled}; keys changed whole with their audit events under the teams as they are: {credentials}); a version that is not approved refused with nothing written: {atomic}; a rollback written once over the activation it read, and refused over any other: {once} (rolled {rolled}, told what is active {told})"
                )
            }))
        }
        .await,
    );
    // Economics (G25; ECON-01, ECON-06): the usage meter and the budget.
    {
        use chrono::{Duration, SubsecRound, Utc};
        use memhouse_core::economics::*;
        let econ = format!("{tenant}-econ");
        let other = format!("{tenant}-econ-other");
        let now = Utc::now().trunc_subsecs(6);
        let (start, end) = PeriodKind::Month.bounds(now);
        let bucket = bucket_of(now);
        let row = |tenant: &str, principal: &str, metric: &str, name: &str, detail: &str, value: i64| UsageDelta {
            tenant: tenant.into(),
            principal: principal.into(),
            bucket,
            metric: metric.into(),
            name: name.into(),
            detail: detail.into(),
            value,
        };
        r.outcome(
            "usage_counts_add_up",
            "a flush adds to the meter's counters (two flushes of one counter sum, also two rows of it in one flush), a storage sample is replaced by a newer one only, rows are read by tenant and window, and nothing of another tenant is read or changed",
            async {
                let sample = |records: i64, at| StorageSample { tenant: econ.clone(), bucket, records, bytes: records * 10, sampled_at: at };
                store.usage_add(&[row(&econ, "agent:a", metric::OP, "remember", "ok", 3), row(&econ, "agent:a", metric::RECALLS, "", "", 2)], &[sample(5, now)]).await?;
                store
                    .usage_add(
                        &[
                            row(&econ, "agent:a", metric::OP, "remember", "ok", 4),
                            row(&econ, "agent:a", metric::OP, "remember", "ok", 1),
                            row(&econ, "agent:b", metric::OP, "remember", "ok", 10),
                            row(&other, "agent:a", metric::OP, "remember", "ok", 100),
                        ],
                        &[sample(4, now - Duration::minutes(5))],
                    )
                    .await?;
                let rows = store.usage_rows(&econ, bucket, bucket + Duration::hours(1)).await?;
                let value = |principal: &str, m: &str| rows.iter().filter(|x| x.principal == principal && x.metric == m).map(|x| x.value).sum::<i64>();
                let summed = value("agent:a", metric::OP) == 8 && value("agent:b", metric::OP) == 10 && value("agent:a", metric::RECALLS) == 2 && rows.len() == 3;
                let isolated = rows.iter().all(|x| x.tenant == econ) && store.usage_rows(&other, bucket, bucket + Duration::hours(1)).await?.iter().map(|x| x.value).sum::<i64>() == 100;
                let windowed = store.usage_rows(&econ, bucket + Duration::hours(1), bucket + Duration::hours(2)).await?.is_empty()
                    && store.usage_rows(&econ, bucket - Duration::hours(1), bucket).await?.is_empty()
                    && store.usage_since(&econ).await? == Some(bucket);
                // A second hour, to be summed with the first: read as a caller would sum the rows.
                let next = bucket + Duration::hours(1);
                store.usage_add(&[UsageDelta { bucket: next, ..row(&econ, "agent:a", metric::OP, "remember", "ok", 6) }], &[]).await?;
                let sums = store.usage_sums(&econ, bucket, next + Duration::hours(1)).await?;
                let by_hand = memhouse_core::economics::summed(store.usage_rows(&econ, bucket, next + Duration::hours(1)).await?, bucket);
                let over_hours = sums.len() == by_hand.len()
                    && by_hand.iter().all(|x| sums.contains(x))
                    && sums.iter().any(|x| x.principal == "agent:a" && x.metric == metric::OP && x.value == 14);
                let samples = store.usage_storage(&econ, bucket, bucket + Duration::hours(1)).await?;
                let sampled = samples.len() == 1 && samples[0].records == 5 && samples[0].sampled_at == now;
                Ok(unless(summed && over_hours && isolated && windowed && sampled, || format!("counters summed: {summed}; over the hours: {over_hours}; another tenant untouched: {isolated}; read by window: {windowed}; the newer sample kept: {sampled}")))
            }
            .await,
        );
        let reserve = |tenant: &str, amount: i64, class: WorkClass, expires: chrono::DateTime<Utc>| ReserveRequest {
            id: Uuid::new_v4(),
            tenant: tenant.into(),
            period_start: start,
            period_end: end,
            amount_micro_usd: amount,
            purpose: "enrichment".into(),
            class,
            now,
            began: Utc::now(),
            expires_at: expires,
            default_cap_micro_usd: 1000,
            soft_pct: 80,
            lower_tier_pct: 90,
            hold: true,
        };
        let later = now + Duration::hours(1);
        let events = |tenant: String, action: &'static str| {
            let store = store.clone();
            async move { anyhow::Ok(store.audit_log(&tenant, 1000).await?.into_iter().filter(|a| a.action == action).count()) }
        };
        r.outcome(
            "budget_reservation_is_atomic",
            "of several reservations asked at once that together exceed the cap, only those that fit are granted: spend and open reservations never exceed the cap; a refusal is counted, a mark is set once with one audit event, and a tenant without a limit is always granted",
            async {
                let mut asked = vec![];
                for _ in 0..8 {
                    let (store, req) = (store.clone(), reserve(&econ, 300, WorkClass::Required, later));
                    asked.push(tokio::spawn(async move { store.budget_reserve(&req).await.map(|o| (req.id, o.granted)) }));
                }
                let mut granted = vec![];
                for a in asked {
                    let (id, ok) = a.await??;
                    if ok {
                        granted.push(id);
                    }
                }
                let reserved = store.budget_reserved(&econ, start).await?;
                anyhow::ensure!(granted.len() == 3, "{} of 8 reservations of 300 were granted under a cap of 1000, not 3 ({reserved} reserved)", granted.len());
                anyhow::ensure!(store.budget_periods(start).await?.iter().any(|p| p.tenant == econ && p.reserved_micro_usd == reserved), "the sums of every tenant do not hold this one's {reserved}");
                let period = store.budget_period(&econ, start).await?.ok_or_else(|| anyhow::anyhow!("no period row was written"))?;
                let fits = reserved == 900 && period.refused_calls == 5 && period.spent_micro_usd == 0;
                // The cap was reached once: one mark, one audit event, however many refusals.
                let marked =
                    period.capped_at.is_some() && period.soft_at.is_some() && events(econ.clone(), "budget.cap_reached").await? == 1 && events(econ.clone(), "budget.soft_threshold").await? == 1;
                // Settled lower than reserved: the room comes back. Settled higher: charged as it was.
                store.budget_settle(granted[0], Settlement::Spent { micro_usd: 100, priced: true }).await?;
                store.budget_settle(granted[1], Settlement::Spent { micro_usd: 450, priced: false }).await?;
                store.budget_settle(granted[2], Settlement::Failed).await?;
                let again = store.budget_settle(granted[2], Settlement::Failed).await?;
                // A call that was not made leaves only its room.
                let unsent = reserve(&econ, 10, WorkClass::Required, later);
                anyhow::ensure!(store.budget_reserve(&unsent).await?.granted && store.budget_settle(unsent.id, Settlement::Unsent).await?, "a call that was not made could not be settled");
                let p = store.budget_period(&econ, start).await?.ok_or_else(|| anyhow::anyhow!("the period row is gone"))?;
                let settled = p.spent_micro_usd == 550 && (p.calls, p.unpriced_calls, p.failed_calls) == (2, 1, 1) && store.budget_reserved(&econ, start).await? == 0 && !again;
                // The tier order under the store's own decision: at 55% all run; the large
                // tier stops at 90%, deferrable work at 80%.
                let take = |amount: i64, class: WorkClass| {
                    let (store, req) = (store.clone(), reserve(&econ, amount, class, later));
                    async move { store.budget_reserve(&req).await.map(|o| (o.granted, o.refusal)) }
                };
                let order = take(300, WorkClass::Deferrable).await? == (false, Some(RefusalKind::Deferred))
                    && take(300, WorkClass::LargeTier).await?.0
                    && take(100, WorkClass::LargeTier).await? == (false, Some(RefusalKind::TierLowered))
                    && take(150, WorkClass::Required).await?.0
                    && take(1, WorkClass::Required).await? == (false, Some(RefusalKind::Cap));
                // Another tenant has the same default cap and its own counter; one without a
                // limit is granted whatever it has spent.
                let own = store.budget_reserve(&reserve(&other, 1000, WorkClass::Required, later)).await?.granted;
                let mut free = reserve(&format!("{econ}-free"), 5_000_000, WorkClass::Required, later);
                free.default_cap_micro_usd = 0;
                let unlimited = store.budget_reserve(&free).await?;
                let unlimited = unlimited.granted && unlimited.cap_micro_usd.is_none();
                Ok(unless(fits && marked && settled && order && own && unlimited, || {
                    format!(
                        "3 of 8 granted and 900 reserved: {fits} ({} granted, {reserved} reserved, {} refused); marked once with one event each: {marked}; settlements: {settled}; the tiers stop in order: {order}; another tenant's own counter: {own}; no limit: {unlimited}",
                        granted.len(),
                        period.refused_calls
                    )
                }))
            }
            .await,
        );
        r.outcome(
            "budget_reservation_lapses_and_keeps_its_period",
            "a reservation that is never settled is charged in full when it lapses, with one audit event; settled late, that charge is replaced by what the call cost, with an audit event, once; its row is gone after a day; a reservation settled after its period ended is charged to the period it was made in",
            async {
                let lapse = format!("{econ}-lapse");
                let (gone, kept) = (reserve(&lapse, 200, WorkClass::Required, now - Duration::seconds(1)), reserve(&lapse, 300, WorkClass::Required, later));
                anyhow::ensure!(store.budget_reserve(&gone).await?.granted && store.budget_reserve(&kept).await?.granted, "the reservations were refused");
                let charged = store.budget_expire(now).await?;
                let p = store.budget_period(&lapse, start).await?.ok_or_else(|| anyhow::anyhow!("no period row"))?;
                let once = store.budget_expire(now).await? == 0 && store.budget_reserved(&lapse, start).await? == 300;
                // It cost more than was reserved, and only the settlement knows it.
                let late = store.budget_settle(gone.id, Settlement::Spent { micro_usd: 450, priced: true }).await?;
                let twice = store.budget_settle(gone.id, Settlement::Spent { micro_usd: 450, priced: true }).await?;
                let after = store.budget_period(&lapse, start).await?.ok_or_else(|| anyhow::anyhow!("no period row"))?;
                let lapsed = charged >= 1
                    && (p.spent_micro_usd, p.expired_micro_usd) == (200, 200)
                    && once
                    && (late, twice) == (true, false)
                    && (after.spent_micro_usd, after.expired_micro_usd, after.calls) == (450, 0, p.calls + 1)
                    && events(lapse.clone(), "budget.reservation_expired").await? == 1
                    && events(lapse.clone(), "budget.reservation_settled_late").await? == 1;
                let old = reserve(&lapse, 10, WorkClass::Required, now - LAPSED_KEPT * 2);
                anyhow::ensure!(store.budget_reserve(&old).await?.granted, "the third reservation was refused");
                store.budget_expire(now - LAPSED_KEPT * 2).await?;
                store.budget_expire(now).await?;
                let removed = !store.budget_settle(old.id, Settlement::Failed).await?;
                // The call straddles the end of its period: settled when the next has begun,
                // it is spend of the period it was reserved in, and the new period starts at 0.
                let mut early = reserve(&lapse, 100, WorkClass::Required, later + Duration::days(40));
                (early.period_start, early.period_end) = (start - Duration::days(31), start);
                anyhow::ensure!(store.budget_reserve(&early).await?.granted, "the earlier period's reservation was refused");
                store.budget_settle(early.id, Settlement::Spent { micro_usd: 70, priced: true }).await?;
                let old = store.budget_period(&lapse, early.period_start).await?.map(|p| p.spent_micro_usd);
                let new = store.budget_period(&lapse, start).await?.map(|p| p.spent_micro_usd);
                let straddled = old == Some(70) && new == Some(460);
                Ok(unless(lapsed && removed && straddled, || format!("lapsed, charged once and put right by a late settlement: {lapsed} ({charged} charged, period {p:?}, then {after:?}); removed after a day: {removed}; the earlier period charged: {straddled} ({old:?}, {new:?})")))
            }
            .await,
        );
        r.outcome(
            "budget_change_is_one_audited_step",
            "a budget change is stored with one audit event that says who, why and the limits before and after; a limit the change does not name stays; the change clears the period's marks; and the new limit is the one the next reservation is decided against",
            async {
                let change = |spend: Option<Limit>, records: Option<Limit>, by: &str, reason: &str| BudgetChange {
                    tenant: econ.clone(),
                    spend,
                    records,
                    bytes: None,
                    by: by.into(),
                    reason: reason.into(),
                    at: now,
                    period_start: start,
                };
                let before = events(econ.clone(), "budget.set").await?;
                let first = store.budget_set(&change(None, Some(Limit::Capped(7)), "ops-1", "kit quota")).await?;
                let second = store.budget_set(&change(Some(Limit::Capped(5000)), None, "ops-2", "kit raise")).await?;
                let stored = store.budget_get(&econ).await?;
                let kept = first.spend == Limit::Default && second.records == Limit::Capped(7) && second.spend == Limit::Capped(5000) && stored.as_ref() == Some(&second);
                let log = store.audit_log(&econ, 1000).await?;
                let last = log.iter().filter(|a| a.action == "budget.set").max_by_key(|a| a.id);
                let audited = events(econ.clone(), "budget.set").await? == before + 2
                    && last.is_some_and(|a| {
                        a.actor == "ops-2" && a.detail["reason"] == "kit raise" && a.detail["before"]["records"]["cap"] == 7 && a.detail["before"]["spend_micro_usd"]["mode"] == "default" && a.detail["after"]["spend_micro_usd"]["cap"] == 5000
                    });
                let p = store.budget_period(&econ, start).await?.ok_or_else(|| anyhow::anyhow!("no period row"))?;
                let cleared = Mark::ALL.iter().all(|m| p.marked(*m).is_none());
                // Decided against the tenant's own limit now, not the default the request carries.
                let raised = store.budget_reserve(&reserve(&econ, 2000, WorkClass::Required, later)).await?;
                let raised = raised.granted && raised.cap_micro_usd == Some(5000);
                let listed = store.budgets().await?.iter().any(|b| b.tenant == econ) && store.budget_get(&other).await?.is_none();
                Ok(unless(kept && audited && cleared && raised && listed, || {
                    format!("unnamed limits kept: {kept}; one event per change with before and after: {audited}; marks cleared: {cleared}; the new limit decides: {raised}; listed, and none for another tenant: {listed}")
                }))
            }
            .await,
        );
        r.outcome(
            "quota_mark_and_storage_are_per_tenant",
            "a tenant's storage is its own records and their content bytes; a mark is set once with its audit event; an erasure that a legal hold keeps from completing says so and leaves the meter rows, and one that completes says so and removes them with the storage samples, budget, period rows and reservations, and leaves another tenant's",
            async {
                let cfg2 = {
                    let mut c = cfg.clone();
                    c.memory.tenant = econ.clone();
                    c
                };
                let e2 = Engine::new(store.clone(), embedder.clone(), None, cfg2);
                let before = store.tenant_storage(&econ).await?;
                let text = "The café keeps 12 tables ☕.";
                remember(&e2, "kit:econ", text).await?;
                let after = store.tenant_storage(&econ).await?;
                let counted = before == (0, 0) && after == (1, text.len() as i64) && store.tenant_storage(&format!("{econ}-nobody")).await? == (0, 0);
                let audit = memhouse_core::intake::AuditEntry { actor: "kit".into(), action: Mark::Quota.action().into(), subject: None, memory_id: None, detail: serde_json::json!({ "records": 1 }) };
                let first = store.budget_mark(&econ, start, end, Mark::Quota, &audit).await?;
                let second = store.budget_mark(&econ, start, end, Mark::Quota, &audit).await?;
                let marked = first && !second && events(econ.clone(), "budget.quota_reached").await? == 1 && store.budget_period(&econ, start).await?.is_some_and(|p| p.quota_at.is_some());
                let hour = bucket + Duration::hours(1);
                let metered = store.usage_rows(&econ, bucket, hour).await?.len();
                let hold = e2.hold_place(&econ, "subject", "kit:econ", "conformance", "conformance").await?;
                let partial = store.erase_tenant(&econ, "conformance").await?;
                let held = metered > 0 && (partial.deleted, partial.complete) == (0, false) && store.usage_rows(&econ, bucket, hour).await?.len() == metered;
                e2.hold_release(&econ, hold.id, "conformance").await?;
                let done = store.erase_tenant(&econ, "conformance").await?;
                let said = held && (done.deleted, done.complete) == (1, true);
                let erased = store.usage_rows(&econ, bucket, hour).await?.is_empty()
                    && store.usage_storage(&econ, bucket, hour).await?.is_empty()
                    && store.usage_since(&econ).await?.is_none()
                    && store.budget_get(&econ).await?.is_none()
                    && store.budget_period(&econ, start).await?.is_none()
                    && store.budget_reserved(&econ, start).await? == 0;
                // Work that began before the erasure reserves nothing, and leaves no row behind.
                let late = store.budget_reserve(&ReserveRequest { began: now - Duration::minutes(1), ..reserve(&econ, 100, WorkClass::Required, later) }).await;
                let erased = erased && late.is_err() && store.budget_period(&econ, start).await?.is_none();
                let other_kept = !store.usage_rows(&other, bucket, hour).await?.is_empty() && store.budget_reserved(&other, start).await? == 1000;
                Ok(unless(counted && marked && said && erased && other_kept, || {
                    format!("storage counted per tenant: {counted} ({before:?} then {after:?}); marked once: {marked}; the erasure says whether it is complete: {said} (under a hold {partial:?}, then {done:?}); erased with the tenant: {erased}; another tenant's rows left: {other_kept}")
                }))
            }
            .await,
        );
        // A tenant of its own: the kit's has policy layers by now.
        let gather = format!("{t}-gather");
        r.outcome(
            "enrichment_rounds_are_gathered",
            "turns that arrive one by one wait in one extraction job until it is full or its conversation is quiet; a job that is due takes no more turns, is late only from then on, and one that still waits does not hold up a later one of its subject",
            async {
                let (tenant, t) = (gather.clone(), gather.as_str());
                let gathering = |quiet: u64| {
                    let mut cfg = (*e.cfg).clone();
                    cfg.memory.tenant = tenant.clone();
                    (cfg.enrich.gather_tokens, cfg.enrich.gather_quiet_secs, cfg.enrich.gather_max_wait_secs) = (100, quiet, 3600);
                    e.clone().reconfigure(cfg)
                };
                let turn = |e: Engine, subject: &'static str, session: &'static str, text: String| async move {
                    let messages = vec![Message { role: "user".into(), content: text, timestamp: None, id: None }];
                    e.ingest(IngestRequest { subject: Some(subject.into()), session_id: Some(session.into()), messages, actor: Some("conformance".into()), wait: true, ..Default::default() }).await
                };
                let done = EnrichOutcome { skipped: true, tier: "rules".into(), ..Default::default() };
                // A full chunk of one conversation, behind another that would wait for an hour.
                let (slow, behind) = (gathering(3600), "kit:gather-behind");
                turn(slow.clone(), behind, "s-a", "We adopted a kitten.".into()).await?;
                turn(slow.clone(), behind, "s-a", "She sleeps on the piano.".into()).await?;
                let waits = store.enrich_claim_for(t, behind, 1, 60).await?.is_empty() && store.enrich_status(t, Some(behind)).await?.oldest_pending_secs.is_none();
                turn(slow, behind, "s-b", format!("I moved. {}", "word ".repeat(150))).await?;
                let mut order = vec![];
                while let Some(j) = store.enrich_claim_for(t, behind, 1, 60).await?.pop() {
                    order.push((j.session_id.clone(), j.round_ids.len()));
                    store.enrich_finish(j.id, j.attempts, None, &done).await?;
                }
                let in_order = order == [("s-a".to_string(), 2), ("s-b".to_string(), 1)];
                // Quiet for long enough, and no worker came: the next turn starts a job of its own.
                let (quick, late) = (gathering(2), "kit:gather-late");
                let began = std::time::Instant::now();
                turn(quick.clone(), late, "s-a", "We adopted a kitten.".into()).await?;
                tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
                turn(quick, late, "s-a", "She sleeps on the piano.".into()).await?;
                // The two seconds of gathering are not lag, before the claim or after it: the lag
                // is at most the time that has passed less those two, however slow the machine is
                // (and a tenth for two clocks). The time after them is.
                let most = || began.elapsed().as_secs_f64() - 2.0 + 0.1;
                let st = store.enrich_status(t, Some(late)).await?;
                let (first_lag, first_most) = (st.oldest_pending_secs.unwrap_or(-1.0), most());
                let claimed = store.enrich_claim_for(t, late, 1, 60).await?;
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let running = store.enrich_status(t, Some(late)).await?.oldest_pending_secs.unwrap_or(-1.0);
                let running_most = most();
                let late_since_due = (0.0..=first_most).contains(&first_lag) && (first_lag + 0.4..=running_most).contains(&running);
                let closed = st.pending == 2 && claimed.len() == 1 && claimed[0].round_ids.len() == 1;
                Ok(unless(waits && in_order && closed && late_since_due, || {
                    format!("waits, and is not late: {waits}; jobs claimed after a full one behind them: {order:?}; a due job is closed: {closed} ({st:?}, claimed {claimed:?}); lag {first_lag} (at most {first_most}), and once claimed {running} (at most {running_most})")
                }))
            }
            .await,
        );
        r.outcome(
            "deferred_enrichment_job_waits",
            "an extraction job put back to wait is not a failed attempt, carries its reason, is counted as deferred and not as pending, is not claimed before its time, and is claimed again once it is due; a worker that lost its claim can neither put the job back nor fail or finish it, nor store what it extracted",
            async {
                let (waits, due) = ("kit:econ-job-waits", "kit:econ-job-due");
                let mut ids = vec![];
                for (subject, until) in [(waits, now + Duration::hours(2)), (due, now - Duration::seconds(1))] {
                    let id = store.enrich_enqueue(t, subject, "s-econ", &[first.id]).await?;
                    let claimed = store.enrich_claim_for(t, subject, 1, 60).await?;
                    anyhow::ensure!(claimed.len() == 1 && claimed[0].id == id && claimed[0].attempts == 1, "the job was not claimed: {claimed:?}");
                    store.enrich_defer(id, 1, until, "the tenant's model budget for the period is used up", None).await?;
                    ids.push(id);
                }
                let st = store.enrich_status(t, Some(waits)).await?;
                let waiting = (st.deferred, st.pending, st.running, st.failed) == (1, 0, 0, 0) && store.enrich_claim_for(t, waits, 1, 60).await?.is_empty();
                // Putting back a job that is not claimed changes nothing: it stays deferred
                // until its own time.
                store.enrich_defer(ids[0], 0, now - Duration::hours(1), "x", None).await?;
                let unchanged = store.enrich_claim_for(t, waits, 1, 60).await?.is_empty() && store.enrich_status(t, Some(waits)).await?.deferred == 1;
                // Due: claimed again, as its first attempt, and no longer counted as deferred.
                let again = store.enrich_claim_for(t, due, 1, 60).await?;
                let st = store.enrich_status(t, Some(due)).await?;
                let resumed = again.len() == 1 && again[0].id == ids[1] && again[0].attempts == 1 && (st.deferred, st.running) == (0, 1);
                store.enrich_finish(ids[1], again[0].attempts, None, &EnrichOutcome { skipped: true, tier: "rules".into(), ..Default::default() }).await?;
                // A worker that outlived its lease: another has claimed the job since.
                let lost = "kit:econ-job-lost";
                let id = store.enrich_enqueue(t, lost, "s-econ", &[first.id]).await?;
                let stale = store.enrich_claim_for(t, lost, 1, -1).await?;
                let current = store.enrich_claim_for(t, lost, 1, 60).await?;
                anyhow::ensure!(stale.len() == 1 && current.len() == 1, "a job whose lease has passed was not claimed again: {stale:?}, {current:?}");
                store.enrich_defer(id, stale[0].attempts, now - Duration::hours(1), "x", None).await?;
                store.enrich_fail(id, stale[0].attempts, "x", 0).await?;
                store.enrich_finish(id, stale[0].attempts, None, &EnrichOutcome::default()).await?;
                let like = store.get(t, first.id).await?.ok_or_else(|| anyhow::anyhow!("the kit's first record is gone"))?;
                let fact = |attempt: i32| {
                    let mut n = NewMemory::new(like.clone(), format!("kit:fact-of-attempt-{attempt}"));
                    (n.memory.id, n.memory.subject) = (Uuid::now_v7(), lost.into());
                    let id = n.memory.id;
                    (id, memhouse_core::intake::IntakeWrite { tenant: t.to_string(), records: vec![n], enriches: Some((current[0].id, attempt)), ..Default::default() })
                };
                let ((old, by_old), (new, by_new)) = (fact(stale[0].attempts), fact(current[0].attempts));
                let refused = !store.apply_intake(&by_old).await? && store.get(t, old).await?.is_none();
                let stored = store.apply_intake(&by_new).await? && store.get(t, new).await?.is_some();
                anyhow::ensure!(refused && stored, "facts of the claim that was lost were refused: {refused}; facts of the claim in force were stored: {stored}");
                let st = store.enrich_status(t, Some(lost)).await?;
                let fenced = (st.running, st.deferred) == (1, 0) && store.enrich_claim_for(t, lost, 1, 60).await?.is_empty();
                store.enrich_finish(id, current[0].attempts, None, &EnrichOutcome { skipped: true, tier: "rules".into(), ..Default::default() }).await?;
                anyhow::ensure!(fenced, "a worker whose lease had passed put back or ended a job that another holds: {st:?}");
                Ok(unless(waiting && unchanged && resumed, || format!("counted as deferred and not claimed: {waiting}; a job that is not claimed is not put back again: {unchanged}; claimed again when due: {resumed} ({again:?}, {st:?})")))
            }
            .await,
        );
        r.outcome(
            "budget_change_wakes_deferred_jobs",
            "a budget change makes the tenant's deferred extraction jobs due in its own transaction; a job that was running during the change, and is put back for a refusal under the old budget, is due at once; one refused under the budget in force waits",
            async {
                let wake = format!("{econ}-wake");
                let claim = |subject: &'static str| {
                    let (store, wake) = (store.clone(), wake.clone());
                    async move {
                        store.enrich_enqueue(&wake, subject, "s-econ", &[first.id]).await?;
                        store.enrich_claim_for(&wake, subject, 1, 60).await?.pop().map(|j| j.id).ok_or_else(|| anyhow::anyhow!("the job of {subject} was not claimed"))
                    }
                };
                let due = |subject: &'static str| {
                    let (store, wake) = (store.clone(), wake.clone());
                    async move { anyhow::Ok(store.enrich_claim_for(&wake, subject, 1, 60).await?.len() == 1) }
                };
                let until = now + Duration::hours(2);
                store.enrich_defer(claim("kit:wake-waits").await?, 1, until, "cap", None).await?;
                let running = claim("kit:wake-runs").await?;
                let change = BudgetChange {
                    tenant: wake.clone(),
                    spend: Some(Limit::Capped(5000)),
                    records: None,
                    bytes: None,
                    by: "ops-1".into(),
                    reason: "kit raise".into(),
                    at: now,
                    period_start: start,
                };
                store.budget_set(&change).await?;
                let woken = due("kit:wake-waits").await?;
                store.enrich_defer(running, 1, until, "cap", None).await?;
                let noticed = due("kit:wake-runs").await?;
                let in_force = store.budget_get(&wake).await?.map(|b| b.updated_at);
                store.enrich_defer(claim("kit:wake-later").await?, 1, until, "cap", in_force).await?;
                let waits = !due("kit:wake-later").await?;
                Ok(unless(woken && noticed && waits, || format!("a waiting job made due: {woken}; a running one put back as due: {noticed}; one refused under the budget in force waits: {waits}")))
            }
            .await,
        );
        for tenant in [&gather, &other, &format!("{econ}-lapse"), &format!("{econ}-free"), &format!("{econ}-wake")] {
            let _ = e
                .forget_by(ForgetRequest {
                    tenant: Some(tenant.to_string()),
                    all: true,
                    confirm: Some(tenant.to_string()),
                    actor: Some("conformance".into()),
                    ..Default::default()
                })
                .await;
        }
    }
    // Consolidation (G25; MEM-06): which event has which summary.
    {
        use chrono::{Duration, SubsecRound, Utc};
        use memhouse_core::consolidation::{KeepOut, ReadEvent, Rollback, AGENT, MARK, RECORD};
        use memhouse_core::intake::{AuditEntry, IntakeWrite};
        let cons = format!("{tenant}-cons");
        let t = cons.as_str();
        let now = Utc::now().trunc_subsecs(6);
        let before = now - Duration::days(90);
        // A record of the tenant to make others from.
        let made = async {
            let mut c = cfg.clone();
            c.memory.tenant = cons.clone();
            let e = Engine::new(store.clone(), embedder.clone(), None, c);
            let id = remember(&e, "kit:cons-template", "The template of the consolidation cases.").await?.id;
            store.get(&cons, id).await?.ok_or_else(|| anyhow::anyhow!("the template was not stored"))
        }
        .await;
        match made {
            Err(e) => r.outcome("consolidation_due", "the consolidation cases could be prepared", Err(e)),
            Ok(template) => {
                // Every event as it was made, for the writes that name what the model read.
                let made = std::sync::Mutex::new(std::collections::HashMap::<Uuid, ReadEvent>::new());
                let read = |ids: &[Uuid]| -> Vec<ReadEvent> {
                    let made = made.lock().unwrap();
                    ids.iter().map(|id| made.get(id).cloned().unwrap_or(ReadEvent { id: *id, content: "?".into(), occurred_at: None, created_at: now })).collect()
                };
                let event = |subject: &str, text: &str, days: i64, f: &dyn Fn(&mut Memory)| {
                    let mut m = template.clone();
                    m.id = Uuid::new_v4();
                    m.subject = subject.into();
                    m.kind = MemoryKind::Episodic;
                    m.content = text.into();
                    m.created_at = now - Duration::days(days);
                    m.valid_from = m.created_at;
                    m.metadata = serde_json::json!({});
                    f(&mut m);
                    let hash = memhouse_core::engine::content_hash(&format!("{}/{text}", m.id));
                    made.lock().unwrap().insert(m.id, (&m).into());
                    NewMemory::new(m, hash)
                };
                let summary = |subject: &str, of: &[Uuid]| {
                    let s = event(subject, "A summary.", 0, &|m| {
                        m.metadata = serde_json::json!({ "derived": true, "source_ids": of, MARK: { "record": RECORD, "sources": of.len() } });
                        m.provenance.agent = Some(AGENT.into());
                    });
                    IntakeWrite { tenant: cons.clone(), records: vec![s], requires: of.to_vec(), consolidates: read(of), ..Default::default() }
                };
                let entry =
                    |action: &str| AuditEntry { actor: "kit".into(), action: action.into(), subject: None, memory_id: None, detail: serde_json::json!({ "reason": "kit" }) };
                let status = |id: Uuid| store_status(store.as_ref(), t, id);
                r.outcome(
                    "consolidation_due",
                    "due events are the committed, episodic, old enough ones with no end, not derived, in groups that share subject, session, scope, labels, source and user and have the smallest size; a group's events come oldest first",
                    async {
                        let s = "kit:cons-due";
                        let mut all: Vec<NewMemory> = (0..3).map(|i| event(s, &format!("plain {i}"), 200 - i, &|_| {})).collect();
                        let plain: Vec<Uuid> = all.iter().map(|n| n.memory.id).collect();
                        all.extend((0..2).map(|i| event(s, &format!("labelled {i}"), 150, &|m| m.labels = vec!["health".into()])));
                        all.extend((0..2).map(|i| event(s, &format!("scoped {i}"), 140, &|m| m.scope.agent = Some("agent:x".into()))));
                        all.extend((0..2).map(|i| event(s, &format!("sourced {i}"), 130, &|m| m.source = "mail".into())));
                        all.extend((0..2).map(|i| event(s, &format!("for a user {i}"), 120, &|m| m.provenance.user = Some("user:lee".into()))));
                        // Every other part of the scope, and the session, sets an event apart as well.
                        let apart: [&dyn Fn(&mut Memory); 5] = [
                            &|m| m.session_id = Some("s-other".into()),
                            &|m| m.scope.org = Some("org:x".into()),
                            &|m| m.scope.team = Some("team:x".into()),
                            &|m| m.scope.user = Some("user:x".into()),
                            &|m| m.scope.session = Some("s-x".into()),
                        ];
                        all.extend(apart.iter().map(|f| event(s, "set apart", 199, *f)));
                        all.push(event(s, "alone", 180, &|m| m.labels = vec!["legal".into()]));
                        let odd: [&dyn Fn(&mut Memory); 7] = [
                            &|m| m.status = MemoryStatus::Quarantined,
                            &|m| m.status = MemoryStatus::Candidate,
                            &|m| m.status = MemoryStatus::Superseded,
                            &|m| m.status = MemoryStatus::Expired,
                            &|m| m.expires_at = Some(m.created_at + Duration::days(900)),
                            &|m| m.kind = MemoryKind::Semantic,
                            &|m| m.metadata = serde_json::json!({ "derived": true, "source_ids": [Uuid::new_v4()] }),
                        ];
                        all.extend(odd.iter().map(|f| event(s, "not an event to summarise", 200, *f)));
                        all.push(event(s, "too young", 10, &|_| {}));
                        store.insert(&all).await?;
                        let groups = store.consolidation_groups(t, before, 2, 50).await?;
                        let sizes: Vec<u64> = groups.iter().map(|g| g.records).collect();
                        let grouped = sizes == [3, 2, 2, 2, 2] && groups[1].key.labels == ["health"] && groups[2].key.scope.agent.as_deref() == Some("agent:x");
                        let got: Vec<Uuid> = store.consolidation_sources(t, &groups[0].key, before, 10).await?.iter().map(|m| m.id).collect();
                        let two = store.consolidation_sources(t, &groups[0].key, before, 2).await?.len() == 2;
                        let b = store.consolidation_backlog(t, before, 2).await?;
                        let backlog = b.records == 11 && b.oldest == Some(all[0].memory.created_at);
                        let elsewhere = store.consolidation_groups(&tenant, before, 1, 50).await?.iter().all(|g| g.key.subject != s);
                        store.delete_subject(t, s, "conformance", true).await?;
                        Ok(unless(grouped && got == plain && two && backlog && elsewhere, || {
                            format!("groups {sizes:?} right: {grouped}; oldest first: {} (cut at the limit: {two}); backlog: {backlog} ({b:?}); nothing of another tenant: {elsewhere}", got == plain)
                        }))
                    }
                    .await,
                );
                r.outcome(
                    "consolidation_once_per_source",
                    "a summary is written with its sources only if each is still due and carries the summary's labels, and none has a summary: of two written at the same time for the same events one is stored; the refused write leaves nothing",
                    async {
                        let s = "kit:cons-once";
                        let ev: Vec<NewMemory> = (0..4).map(|i| event(s, &format!("event {i}"), 200, &|_| {})).collect();
                        store.insert(&ev).await?;
                        let ids: Vec<Uuid> = ev.iter().map(|n| n.memory.id).collect();
                        let (a, b) = (summary(s, &ids[..3]), summary(s, &ids[1..]));
                        let (x, y) = tokio::join!(store.apply_intake(&a), store.apply_intake(&b));
                        let (x, y) = (x?, y?);
                        let one = x != y;
                        let (kept, lost) = if x { (&a, &b) } else { (&b, &a) };
                        let lost_gone = store.get(t, lost.records[0].memory.id).await?.is_none() && store.get(t, kept.records[0].memory.id).await?.is_some();
                        let again = store.apply_intake(&summary(s, &ids[1..2])).await?;
                        let c = store.consolidation_counts(t).await?;
                        let counted = (c.summaries, c.sources) == (1, 3);
                        let free = if x { ids[3] } else { ids[0] };
                        let mut other = summary(s, &[free]);
                        other.records[0].memory.labels = vec!["health".into()];
                        let relabelled = store.apply_intake(&other).await?;
                        let missing = store.apply_intake(&summary(s, &[free, Uuid::new_v4()])).await?;
                        store.delete_subject(t, s, "conformance", true).await?;
                        let c = store.consolidation_counts(t).await?;
                        Ok(unless(one && lost_gone && !again && counted && !relabelled && !missing && c == Default::default(), || {
                            format!("one of two stored: {one}, the other left nothing: {lost_gone}; a third stored: {again}; counted: {counted}; stored under other labels: {relabelled}, with a missing source: {missing}; rows left after the subject's erasure: {c:?}")
                        }))
                    }
                    .await,
                );
                r.outcome(
                    "consolidation_follows_its_sources",
                    "a change of a source's status, labels or expiry withdraws its summary with it, and a sweep removes the summary with an audit event and makes the other sources due again; a source that is deleted takes the summary along; a quarantined summary is withdrawn for good and its sources are kept out; an imported summary is stored withdrawn when one of its events is missing, is a record of another kind, has another access key or is not what it may stand for; an ordinary record with a key of that name is no summary",
                    async {
                        let mut failed: Vec<&str> = vec![];
                        for case in ["status", "labels", "session", "delete", "quarantined"] {
                            let s = format!("kit:cons-follow-{case}");
                            let ev: Vec<NewMemory> = (0..3).map(|i| event(&s, &format!("event {i}"), 200, &|m| m.scope.session = Some("s-1".into()))).collect();
                            store.insert(&ev).await?;
                            let ids: Vec<Uuid> = ev.iter().map(|n| n.memory.id).collect();
                            let w = summary(&s, &ids);
                            let id = w.records[0].memory.id;
                            let mut w = w;
                            w.records[0].memory.scope.session = Some("s-1".into());
                            anyhow::ensure!(store.apply_intake(&w).await?, "the summary was not written");
                            let mut ok = status(id).await? == Some(MemoryStatus::Committed);
                            let due_after = match case {
                                "status" => {
                                    store.set_status(t, ids[0], MemoryStatus::Quarantined).await?;
                                    2
                                }
                                "labels" => {
                                    store.set_labels(t, ids[0], &["health".to_string()]).await?;
                                    2
                                }
                                "delete" => {
                                    store.delete(t, ids[0], "conformance").await?;
                                    2
                                }
                                "quarantined" => {
                                    store.set_status(t, id, MemoryStatus::Quarantined).await?;
                                    store.set_status(t, ids[0], MemoryStatus::Expired).await?;
                                    0
                                }
                                _ => {
                                    store.set_superseded(t, ids[0], ids[1]).await?;
                                    2
                                }
                            };
                            let expect = match case {
                                "delete" => None,
                                "quarantined" => Some(MemoryStatus::Rejected),
                                _ => Some(MemoryStatus::Expired),
                            };
                            ok &= status(id).await? == expect;
                            let swept = store.consolidation_drop_withdrawn(t, 10).await?;
                            ok &= swept == u64::from(case != "delete") && status(id).await?.is_none();
                            let events = store.audit_log(t, 50).await?.iter().filter(|a| a.action == "consolidation.withdraw" && a.memory_id == Some(id)).count();
                            ok &= events == usize::from(case != "delete");
                            let due: u64 = store.consolidation_groups(t, before, 1, 50).await?.iter().filter(|g| g.key.subject == s && g.key.labels.is_empty()).map(|g| g.records).sum();
                            ok &= due == due_after;
                            if !ok {
                                failed.push(case);
                            }
                            store.delete_subject(t, &s, "conformance", true).await?;
                        }
                        for (case, expect) in [
                            ("imported", MemoryStatus::Committed),
                            ("imported, an event missing", MemoryStatus::Expired),
                            ("imported, naming no event", MemoryStatus::Expired),
                            ("imported, an event quarantined", MemoryStatus::Expired),
                            ("imported, an event relabelled", MemoryStatus::Expired),
                            ("imported, an event of another scope", MemoryStatus::Expired),
                            ("imported, an event of another user", MemoryStatus::Expired),
                            ("imported, a record that is no event", MemoryStatus::Expired),
                            ("imported as a candidate, an event missing", MemoryStatus::Expired),
                            ("imported quarantined, an event missing", MemoryStatus::Rejected),
                            ("imported quarantined, an event of another subject", MemoryStatus::Rejected),
                        ] {
                            let s = "kit:cons-import";
                            let ev: Vec<NewMemory> = (0..2)
                                .map(|i| {
                                    event(s, &format!("event {i}"), 200, &|m| {
                                        if i == 0 && case.ends_with("that is no event") {
                                            m.kind = MemoryKind::Semantic;
                                        } else if i == 0 && case.ends_with("another subject") {
                                            m.subject = "kit:cons-elsewhere".into();
                                        } else if i == 0 && case.ends_with("scope") {
                                            m.scope.team = Some("team:x".into());
                                        } else if i == 0 && case.ends_with("user") {
                                            m.provenance.user = Some("user:lee".into());
                                        }
                                    })
                                })
                                .collect();
                            store.insert(&ev).await?;
                            let mut ids: Vec<Uuid> = ev.iter().map(|n| n.memory.id).collect();
                            if case.ends_with("missing") {
                                ids.push(Uuid::new_v4());
                            } else if case.ends_with("naming no event") {
                                ids.clear();
                            } else if case.ends_with("event quarantined") {
                                store.set_status(t, ids[0], MemoryStatus::Quarantined).await?;
                            } else if case.ends_with("relabelled") {
                                store.set_labels(t, ids[0], &["health".to_string()]).await?;
                            }
                            let mut n = summary(s, &ids).records.remove(0);
                            if case.starts_with("imported quarantined") {
                                n.memory.status = MemoryStatus::Quarantined;
                            } else if case.starts_with("imported as a candidate") {
                                n.memory.status = MemoryStatus::Candidate;
                            }
                            let id = n.memory.id;
                            store.insert(&[n]).await?;
                            if status(id).await? != Some(expect) || store.consolidation_drop_withdrawn(t, 10).await? != u64::from(expect != MemoryStatus::Committed) {
                                failed.push(case);
                            }
                            // The refusal of the summary says nothing about the event that was not its own.
                            let elsewhere = store.consolidation_groups(t, before, 1, 50).await?.iter().any(|g| g.key.subject == "kit:cons-elsewhere");
                            if elsewhere != case.ends_with("another subject") {
                                failed.push(case);
                            }
                            for s in [s, "kit:cons-elsewhere"] {
                                store.delete_subject(t, s, "conformance", true).await?;
                            }
                        }
                        // Records whose own metadata uses the key, from before it was reserved, also
                        // by an agent of that name.
                        let own = [
                            (serde_json::json!({ MARK: false }), None),
                            (serde_json::json!({ MARK: "weekly" }), Some(AGENT)),
                            (serde_json::json!({ MARK: { "by": "ops" } }), None),
                            (serde_json::json!({ MARK: { "sources": 2 } }), Some(AGENT)),
                            (serde_json::json!({ MARK: { "sources": 2 }, "source_ids": [Uuid::new_v4()] }), Some(AGENT)),
                            (serde_json::json!({ MARK: { "record": RECORD, "sources": 2 }, "source_ids": [Uuid::new_v4()] }), None),
                        ];
                        for (metadata, agent) in own {
                            let s = "kit:cons-other";
                            let with = |status: MemoryStatus| {
                                event(s, "An ordinary record.", 200, &|m| {
                                    m.status = status;
                                    m.metadata = metadata.clone();
                                    m.provenance.agent = agent.map(Into::into);
                                })
                            };
                            // A committed one is not withdrawn for a source that is not here.
                            let (n, live) = (with(MemoryStatus::Expired), with(MemoryStatus::Committed));
                            let (id, live_id) = (n.memory.id, live.memory.id);
                            store.insert(&[n, live]).await?;
                            if status(live_id).await? != Some(MemoryStatus::Committed) {
                                failed.push("an ordinary record was withdrawn");
                            }
                            if store.consolidation_drop_withdrawn(t, 10).await? != 0 || status(id).await?.is_none() {
                                failed.push("an ordinary record was swept");
                            }
                            store.delete_subject(t, s, "conformance", true).await?;
                        }
                        Ok(unless(failed.is_empty(), || format!("the summary did not follow its source: {failed:?}")))
                    }
                    .await,
                );
                r.outcome(
                    "consolidation_rollback",
                    "a rollback removes the summary, leaves every source as it was, writes its audit event, and keeps the sources out until they are allowed again; a record that is no summary, or another tenant's, is refused; a summary forgotten by its id keeps its sources out too; the events of a refused summary are kept out only if all of them are still as they were read, each with a row in the deletion ledger; neither a summary nor a refusal applies to a record that replaced an event under its id",
                    async {
                        let s = "kit:cons-back";
                        let ev: Vec<NewMemory> = (0..3).map(|i| event(s, &format!("event {i}"), 200, &|_| {})).collect();
                        store.insert(&ev).await?;
                        let ids: Vec<Uuid> = ev.iter().map(|n| n.memory.id).collect();
                        let lines = || async { anyhow::Ok(serde_json::to_string(&store.export_records(t, Some(s), None, 50).await?)?) };
                        let was = lines().await?;
                        let w = summary(s, &ids);
                        let id = w.records[0].memory.id;
                        anyhow::ensure!(store.apply_intake(&w).await?, "the summary was not written");
                        let no_summary = store.consolidation_rollback(t, ids[0], "ops", &entry("consolidation.rollback")).await? == Rollback::NotFound;
                        let foreign = store.consolidation_rollback(&tenant, id, "ops", &entry("consolidation.rollback")).await? == Rollback::NotFound;
                        let done = store.consolidation_rollback(t, id, "ops", &AuditEntry { memory_id: Some(id), ..entry("consolidation.rollback") }).await? == Rollback::Done { sources: 3 };
                        let same = lines().await? == was;
                        let audited = store.audit_log(t, 20).await?.iter().any(|a| a.action == "consolidation.rollback" && a.memory_id == Some(id) && a.detail["source_ids"].as_array().map(Vec::len) == Some(3));
                        let due = || async { anyhow::Ok(store.consolidation_backlog(t, before, 1).await?.records) };
                        let out = due().await? == 0 && !store.apply_intake(&summary(s, &ids)).await?;
                        let allowed = store.consolidation_allow(t, Some(s), "ops").await? == 3 && due().await? == 3;
                        let again = summary(s, &ids);
                        let stored = store.apply_intake(&again).await?;
                        store.delete(t, again.records[0].memory.id, "conformance").await?;
                        let forgotten = stored && due().await? == 0 && store.consolidation_counts(t).await?.kept_out == 3;
                        // Refused events are kept out all together, or, when one is not what it was, not at all.
                        store.consolidation_allow(t, Some(s), "ops").await?;
                        let key = store.consolidation_groups(t, before, 1, 50).await?.into_iter().find(|g| g.key.subject == s).ok_or_else(|| anyhow::anyhow!("no group is due"))?.key;
                        let refuse = |ids: Vec<Uuid>| {
                            let (store, key, entry, events) = (&store, &key, entry("consolidation.refuse"), read(&ids));
                            async move { store.consolidation_keep_out(t, key, &events, KeepOut::Refused, &entry).await }
                        };
                        let mut unknown = !refuse(vec![ids[0], Uuid::new_v4()]).await?;
                        store.set_labels(t, ids[0], &["health".to_string()]).await?;
                        unknown &= !refuse(ids.clone()).await? && store.consolidation_counts(t).await?.kept_out == 0;
                        unknown &= refuse(ids[1..].to_vec()).await? && store.consolidation_counts(t).await?.kept_out == 2;
                        store.consolidation_allow(t, Some(s), "ops").await?;
                        let mut in_ledger = store.consolidation_keep_out(t, &key, &read(&ids[1..]), KeepOut::Unusable, &entry("consolidation.refuse")).await?;
                        let rows = store.ledger_export().await?;
                        for why in [KeepOut::Refused, KeepOut::Unusable] {
                            let of: Vec<Uuid> = rows.iter().filter(|l| l.tenant == t && l.scope == why.ledger_scope()).filter_map(|l| l.memory_id).filter(|id| ids.contains(id)).collect();
                            in_ledger &= of.len() == 2 && ids[1..].iter().all(|id| of.contains(id));
                        }
                        // An import can bring another record back under the id of an event that was
                        // deleted while the model read it: nothing that came of the reading is about it.
                        store.consolidation_allow(t, Some(s), "ops").await?;
                        store.delete(t, ids[1], "conformance").await?;
                        let mut other = event(s, "another event", 200, &|_| {});
                        other.memory.id = ids[1];
                        store.insert(&[other]).await?;
                        let replaced = !store.apply_intake(&summary(s, &ids[1..])).await? && !refuse(ids[1..].to_vec()).await? && store.consolidation_counts(t).await? == Default::default();
                        store.delete_subject(t, s, "conformance", true).await?;
                        Ok(unless(replaced && no_summary && foreign && done && same && audited && out && allowed && forgotten && unknown && in_ledger, || {
                            format!("refused for no summary {no_summary} and for another tenant {foreign}; done {done}; sources unchanged {same}; audited {audited}; kept out {out}; allowed again {allowed}; forgotten keeps out {forgotten}; no mark for a batch with an unknown or a relabelled event, and one for each of an unchanged batch {unknown}; its rows in the deletion ledger {in_ledger}; nothing said about a record that replaced an event since {replaced}")
                        }))
                    }
                    .await,
                );
            }
        }
        let _ = e.forget_by(ForgetRequest { tenant: Some(cons.clone()), all: true, confirm: Some(cons.clone()), actor: Some("conformance".into()), ..Default::default() }).await;
    }
    // Leave the store as it was found, apart from its audit log.
    let _ = e.forget_by(ForgetRequest { tenant: Some(tenant.clone()), all: true, confirm: Some(tenant.clone()), actor: Some("conformance".into()), ..Default::default() }).await;
    r
}

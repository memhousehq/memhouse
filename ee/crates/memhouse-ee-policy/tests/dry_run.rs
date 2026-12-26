// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! Policy dry run on the Lite store (POL-05): each write decision a
//! stricter candidate changes is counted, what cannot be re-evaluated is counted apart, the
//! recall difference names the records a candidate would drop, a layer's candidate is held to
//! its own traffic, the bounds hold, and a dry run changes nothing but one audit event. The
//! properties that depend on the store run on Postgres too (`governance.rs`).

use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::caller::Caller;
use memhouse_core::config::ClassifierKind;
use memhouse_core::eval::Suite;
use memhouse_core::identity::{perm, Identity, Principal, PrincipalKind, Via};
use memhouse_core::traits::{EmbedKind, Embedder, Reranker};
use memhouse_core::types::{ForgetRequest, MemoryKind, MemoryStatus, RecallRequest, RememberRequest, Scope};
use memhouse_core::{Config, Engine, Store};
use memhouse_ee_policy::{layered, DryRunOutcome, LayerSpec, Layers, PolicyDryRun, PolicyDryRunRequest};
use memhouse_store_sqlite::SqliteStore;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

const T: &str = "acme";
const DIM: usize = 16;
/// An agent of the support team whose writes commit.
const BOT: &str = "agent:support-bot";
/// An agent of no team whose writes commit.
const OTHER: &str = "agent:sales-bot";
/// An agent without a commit grant: its writes are proposals.
const PROPOSER: &str = "agent:intern-bot";
const SUBJECT: &str = "customer:1";

async fn engine_with(dir: &Path, tweak: impl FnOnce(&mut Config)) -> Engine {
    engine_on(dir, Arc::new(HashEmbedder::new(DIM)), tweak).await
}

async fn engine_on(dir: &Path, embedder: Arc<dyn Embedder>, tweak: impl FnOnce(&mut Config)) -> Engine {
    let store = SqliteStore::open(&dir.join("memhouse.db"), "").unwrap();
    store.migrate(DIM, embedder.id()).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = DIM;
    cfg.memory.tenant = T.into();
    tweak(&mut cfg);
    let e = layered(Engine::new(Arc::new(store), embedder, None, cfg));
    for (id, team, can_commit) in [(BOT, Some("support"), true), (OTHER, None, true), (PROPOSER, None, false)] {
        let mut p = Principal::new(id, T, PrincipalKind::Agent, "test");
        p.team = team.map(String::from);
        p.can_commit = can_commit;
        e.store.principal_put(&p).await.unwrap();
    }
    e
}

async fn engine(dir: &Path) -> Engine {
    engine_with(dir, |_| {}).await
}

async fn caller(e: &Engine, id: &str) -> Caller {
    let p = e.store.principal_get(id).await.unwrap().unwrap();
    e.caller(Identity { scopes: p.kind.permissions(), principal: p, user: None, key_id: None, expires_at: None, via: Via::Key })
}

fn spec(scope: &str, extra: &str) -> LayerSpec {
    LayerSpec::parse(&format!("name = \"t\"\n[scope]\ntenant = \"{T}\"\n{scope}\n{extra}")).unwrap()
}

fn write(kind: MemoryKind, content: &str, labels: &[&str]) -> RememberRequest {
    RememberRequest {
        tenant: Some(T.into()),
        subject: Some(SUBJECT.into()),
        content: content.into(),
        kind: Some(kind),
        labels: labels.iter().map(|l| l.to_string()).collect(),
        wait: true,
        ..Default::default()
    }
}

/// A request that leaves the gate out: these tests are about traffic, and replay no suite.
fn request(spec: LayerSpec) -> PolicyDryRunRequest {
    PolicyDryRunRequest { gate: Some(false), ..PolicyDryRunRequest::new(spec) }
}

async fn audits(e: &Engine, action: &str) -> Vec<serde_json::Value> {
    let mut all: Vec<_> = e.store.audit_log(T, 10_000).await.unwrap().into_iter().filter(|a| a.action == action).collect();
    all.sort_by_key(|a| a.id);
    all.into_iter().map(|a| a.detail).collect()
}

/// The number of rows of every table of the database file.
fn counts(dir: &Path) -> BTreeMap<String, i64> {
    let raw = rusqlite::Connection::open(dir.join("memhouse.db")).unwrap();
    let names: Vec<String> = raw
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'mh_%' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    names.into_iter().map(|n| (n.clone(), raw.query_row(&format!("SELECT count(*) FROM \"{n}\""), [], |r| r.get(0)).unwrap())).collect()
}

/// The tables whose counts differ, with the difference.
fn changed(before: &BTreeMap<String, i64>, after: &BTreeMap<String, i64>) -> Vec<(String, i64)> {
    after.iter().filter(|(t, n)| before.get(*t) != Some(*n)).map(|(t, n)| (t.clone(), n - before.get(t).copied().unwrap_or(0))).collect()
}

/// What off-request tasks write (a recall's explanation) is in the file before a count.
async fn quiet() {
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
}

fn change<'a>(r: &'a PolicyDryRun, class: &str) -> Vec<(&'a str, &'a str, usize)> {
    r.writes.changes.iter().filter(|c| c.class == class).map(|c| (c.from.as_str(), c.to.as_str(), c.count)).collect()
}

async fn recalled(e: &Engine, query: &str) -> Vec<uuid::Uuid> {
    let r = e.recall(RecallRequest { tenant: Some(T.into()), subject: Some(SUBJECT.into()), query: query.into(), ..Default::default() }).await.unwrap();
    r.hits.into_iter().map(|h| h.memory.id).collect()
}

const LONG: &str = "The quarterly review of the northern accounts found that the renewal talks with the harbour office went well and that the open \
    questions about delivery windows, invoicing addresses and the named contacts for escalation were all answered in writing by the end of the week as agreed.";

/// Every write decision a stricter candidate changes is counted under its class, with the ids
/// of the records, and the dry run writes one audit event and nothing else.
#[tokio::test]
async fn a_stricter_candidate_is_counted_by_decision_class_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let (bot, proposer) = (caller(&e, BOT).await, caller(&e, PROPOSER).await);
    let fact = bot.remember(write(MemoryKind::Semantic, "Ana keeps her registered office in Lisbon.", &[])).await.unwrap();
    let document = bot.remember(write(MemoryKind::Document, "The framework contract with the harbour office runs to the end of the decade.", &[])).await.unwrap();
    let long = bot.remember(write(MemoryKind::Semantic, LONG, &[])).await.unwrap();
    let email = bot.remember(write(MemoryKind::Semantic, "Send the renewal papers to ana@example.com before the review.", &[])).await.unwrap();
    let labelled = bot.remember(write(MemoryKind::Semantic, "The legal team keeps the signed originals in the vault.", &["legal"])).await.unwrap();
    let proposed = proposer.remember(write(MemoryKind::Semantic, "Ben prefers the invoices to arrive on the first working day.", &[])).await.unwrap();
    // Under the default policy an agent's proposal is admitted at once: all six are committed.
    for r in [&fact, &document, &long, &email, &labelled, &proposed] {
        assert_eq!(r.status, MemoryStatus::Committed, "{:?}", r.note);
    }
    assert!(LONG.chars().count() > 200);
    let stricter = spec(
        "",
        "[memory_types]\nallowed = [\"semantic\", \"preference\", \"episodic\", \"working\"]\n[write_gate]\nadmission = \"review\"\nmax_content_chars = 200\n\
         [redaction]\ncategories = [\"secret\", \"card\", \"ssn\", \"iban\", \"email\"]\n[recall]\ndenied_labels = [\"legal\"]",
    );
    let query = "Where are the signed originals kept?";
    let (running, returned) = (e.policy_for(T).await.unwrap().version.clone(), recalled(&e, query).await);
    quiet().await;
    let before = counts(dir.path());

    let r = Layers::of(&e).dry_run(T, &request(stricter.clone()), "cli:ada").await.unwrap();
    assert_eq!((r.layer.as_str(), r.outcome, r.current.as_str()), ("org", DryRunOutcome::Evaluated, running.as_str()));
    assert!(r.candidate.starts_with("draft-"), "{}", r.candidate);
    assert!(r.settings.iter().any(|s| s.path == "write_gate.max_content_chars" && s.to == 200));
    let c = &r.coverage;
    assert_eq!((c.records_read, c.records_examined, c.records_other_layers, c.reevaluable, c.not_reevaluable), (6, 6, 0, 6, 0));
    assert!(c.skipped.is_empty(), "{:?}", c.skipped);
    assert_eq!(change(&r, "kind"), vec![("stored", "refused: kind not allowed", 1)]);
    assert_eq!(change(&r, "length"), vec![("stored", "refused: over max_content_chars", 1)]);
    assert_eq!(change(&r, "label"), vec![("stored", "refused: label denied", 1)]);
    assert_eq!(change(&r, "redaction"), vec![("email kept", "email redacted", 1)]);
    assert_eq!(change(&r, "gate"), vec![("committed", "candidate (review)", 1)]);
    assert_eq!((r.writes.changed, r.writes.would_refuse, r.writes.would_review, r.writes.would_redact), (5, 3, 1, 1));
    let sample = |class: &str| r.writes.changes.iter().find(|c| c.class == class).unwrap().sample.clone();
    for (class, id, kind) in [
        ("kind", document.id, MemoryKind::Document),
        ("length", long.id, MemoryKind::Semantic),
        ("label", labelled.id, MemoryKind::Semantic),
        ("redaction", email.id, MemoryKind::Semantic),
        ("gate", proposed.id, MemoryKind::Semantic),
    ] {
        let s = sample(class);
        assert_eq!((s.len(), s[0].id, s[0].kind), (1, id, kind), "{class}");
        assert!(s[0].content.is_none(), "content is not in a report that did not ask for it");
    }
    assert!(!serde_json::to_string(&r).unwrap().contains("ana@example.com"));
    assert_eq!(r.gate.status, "not_run");

    // Nothing changed but the audit log, by one event; the policy and a recall are as before.
    quiet().await;
    assert_eq!(changed(&before, &counts(dir.path())), vec![("mh_audit".to_string(), 1)]);
    let events = audits(&e, "policy.dry_run").await;
    assert_eq!(events.len(), 1);
    let d = &events[0];
    assert_eq!((d["spec_hash"].as_str(), d["layer"].as_str(), d["gate"].as_str()), (Some(r.spec_hash.as_str()), Some("org"), Some("not_run")));
    assert_eq!((d["records_examined"].as_u64(), d["records_changed"].as_u64(), d["would_refuse"].as_u64()), (Some(6), Some(5), Some(3)));
    assert!(d.get("content_shown").is_none() && !d.to_string().contains("example.com"));
    assert_eq!(e.policy_for(T).await.unwrap().version, running);
    assert!(e.policy_status(T).await.unwrap().specs.is_empty());
    assert_eq!(recalled(&e, query).await, returned);

    // The operator may ask for the start of each sampled record; the event names what was shown.
    let shown = Layers::of(&e).dry_run(T, &PolicyDryRunRequest { show_content: true, ..request(stricter.clone()) }, "cli:ada").await.unwrap();
    let s = &shown.writes.changes.iter().find(|c| c.class == "redaction").unwrap().sample[0];
    assert!(s.content.as_deref().is_some_and(|c| c.contains("ana@example.com")));
    assert_eq!(audits(&e, "policy.dry_run").await[1]["content_shown"].as_array().map(Vec::len), Some(5));

    // The human report is a table of the same counts.
    let text = r.text();
    for expected in ["6 examined", "refused: kind not allowed", "candidate (review)", "email redacted", "regression gate not run", "5 of 6 records change"] {
        assert!(text.contains(expected), "{expected:?} is missing from:\n{text}");
    }
}

/// A caller needs `policy:propose` for a dry run and `memory:read` for content, and is shown,
/// and even told the ids of, only the records its own access decision lets it read.
#[tokio::test]
async fn content_is_shown_only_to_a_reader_who_may_read_it() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let bot = caller(&e, BOT).await;
    let open = bot.remember(write(MemoryKind::Document, "The framework contract runs to the end of the decade.", &[])).await.unwrap();
    let hr = bot.remember(write(MemoryKind::Document, "The salary bands of the harbour office are reviewed in spring.", &["hr"])).await.unwrap();
    let candidate = spec("", "[memory_types]\nallowed = [\"semantic\", \"episodic\", \"working\"]");
    let with_content = PolicyDryRunRequest { show_content: true, ..request(candidate.clone()) };
    // An agent holds neither permission.
    let refused = format!("{:#}", Layers::dry_run_for(&bot, &request(candidate.clone())).await.unwrap_err());
    assert!(refused.contains("policy:propose"), "{refused}");
    // A proposer without `memory:read` gets the report, and no content.
    let mut p = Principal::new("admin:proposer", T, PrincipalKind::Admin, "test");
    p.denied_labels = vec!["hr".into()];
    e.store.principal_put(&p).await.unwrap();
    let as_with = |scopes: &[&str]| {
        e.caller(Identity { scopes: scopes.iter().map(|s| s.to_string()).collect(), principal: p.clone(), user: None, key_id: None, expires_at: None, via: Via::Key })
    };
    let proposer = as_with(&[perm::POLICY_PROPOSE]);
    let r = Layers::dry_run_for(&proposer, &request(candidate.clone())).await.unwrap();
    assert_eq!((r.writes.would_refuse, r.writes.changes[0].count, r.writes.changes[0].sample.len()), (2, 2, 0), "counted, not named");
    assert!(format!("{:#}", Layers::dry_run_for(&proposer, &with_content).await.unwrap_err()).contains("memory:read"));
    // With it, the record whose label the principal may not read is counted alone.
    let r = Layers::dry_run_for(&as_with(&[perm::POLICY_PROPOSE, perm::READ]), &with_content).await.unwrap();
    let sample = &r.writes.changes[0].sample;
    assert_eq!((r.writes.changes[0].count, sample.len(), sample[0].id), (2, 1, open.id));
    assert!(sample[0].content.as_ref().is_some_and(|c| c.starts_with("The framework contract")));
    assert!(!serde_json::to_string(&r).unwrap().contains(&hr.id.to_string()));
    let last = audits(&e, "policy.dry_run").await.pop().unwrap();
    assert_eq!(last["content_shown"], serde_json::json!([open.id]));
}

/// Stored text is the text after redaction: where the two policies treat an already redacted
/// category differently the record is counted as not re-evaluable, never as a change; and a
/// statement that would need a model is not classified.
#[tokio::test]
async fn what_cannot_be_reevaluated_is_counted_apart() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    // The running policy redacts addresses; the candidate would not (governance does not ask for it).
    let v = Layers::of(&e).propose(T, &spec("", "[redaction]\ncategories = [\"secret\", \"card\", \"ssn\", \"iban\", \"email\"]"), "cli:ada", None).await.unwrap().record.version;
    Layers::of(&e).approve(T, v, "Dana", false).await.unwrap();
    let bot = caller(&e, BOT).await;
    let stored = bot.remember(write(MemoryKind::Semantic, "Send the renewal papers to ana@example.com before the review.", &[])).await.unwrap();
    assert!(e.store.get(T, stored.id).await.unwrap().unwrap().content.contains("[REDACTED:email]"));
    bot.remember(write(MemoryKind::Semantic, "Ana keeps her registered office in Lisbon.", &[])).await.unwrap();
    let looser = spec("", "[ranking]\nrecency_weight = 0.2");
    let r = Layers::of(&e).dry_run(T, &request(looser), "cli:ada").await.unwrap();
    assert!(r.settings.iter().any(|s| s.path == "redaction.categories"));
    let c = &r.coverage;
    assert_eq!((c.records_examined, c.reevaluable, c.not_reevaluable), (2, 1, 1));
    assert_eq!(c.not_reevaluable_reasons.get("already_redacted"), Some(&1));
    assert!(r.writes.changes.is_empty(), "{:?}", r.writes.changes);
    assert!(r.text().contains("not re-evaluable: 1 already_redacted"));

    // A `reject` is known all the same: the mark says the text held an address.
    let reject = spec("", "[redaction]\ncategories = [\"secret\", \"card\", \"ssn\", \"iban\", \"email\"]\n[redaction.actions]\nemail = \"reject\"");
    let r = Layers::of(&e).dry_run(T, &request(reject), "cli:ada").await.unwrap();
    assert_eq!(change(&r, "redaction"), vec![("stored", "refused: holds email (reject)", 1)]);
    assert_eq!((r.coverage.not_reevaluable, r.writes.would_refuse, r.writes.would_redact), (0, 1, 1));

    // A gate that judges statements, on records that carry none: the rules read them where
    // the classifier is the rules, and nothing is classified where it is a model.
    for (kind, reason) in [(ClassifierKind::Rules, None), (ClassifierKind::Llm, Some(&1usize))] {
        let dir = tempfile::tempdir().unwrap();
        let e = engine_with(dir.path(), |cfg| cfg.intake.classifier = kind).await;
        let note = e
            .remember(RememberRequest { actor: Some("cli".into()), ..write(MemoryKind::Episodic, "Ana said she plans to move the office to Porto next year.", &[]) })
            .await
            .unwrap();
        assert_eq!(note.status, MemoryStatus::Committed);
        let judged = spec("", "[types.episodic]\ngate = \"full\"");
        let r = Layers::of(&e).dry_run(T, &request(judged), "cli:ada").await.unwrap();
        assert_eq!(r.coverage.not_reevaluable_reasons.get("needs_model"), reason, "{kind:?}");
        match kind {
            ClassifierKind::Rules => assert_eq!(change(&r, "gate"), vec![("committed", "candidate (plan)", 1)]),
            _ => assert!(r.writes.changes.is_empty(), "{:?}", r.writes.changes),
        }
    }
}

fn suite() -> Suite {
    serde_json::from_str(
        r#"{"name":"desk","conversations":[{"id":"a","sessions":[{"turns":[{"say":"Ana keeps her registered office in Lisbon.","key":"office"}],
            "ask":[{"q":"Where is the registered office of Ana?","key":"office"}]}]}]}"#,
    )
    .unwrap()
}

/// The same questions are asked under both policies through the recall path: the operator's
/// queries, the suites' questions and the recalls recorded in the window. The report names
/// the records a candidate would no longer return.
#[tokio::test]
async fn the_recall_difference_names_what_a_candidate_would_drop() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let bot = caller(&e, BOT).await;
    let office = bot.remember(write(MemoryKind::Semantic, "Ana keeps her registered office in Lisbon.", &[])).await.unwrap();
    let vault = bot.remember(write(MemoryKind::Semantic, "The signed originals of the registered office lease are kept in the vault.", &["legal"])).await.unwrap();
    e.eval_suite_put(T, &suite(), "cli:ada").await.unwrap();
    // A recall of the window, recorded with its explanation as every recall is.
    let recorded = "Which papers of the registered office lease are in the vault?";
    assert!(recalled(&e, recorded).await.contains(&vault.id));
    quiet().await;
    e.usage_flush().await.unwrap();
    let before = counts(dir.path());
    let candidate = spec("", "[recall]\ndenied_labels = [\"legal\"]");
    let operator = "Where are the signed originals of the lease kept?";
    let r = Layers::of(&e).dry_run(T, &PolicyDryRunRequest { queries: vec![operator.into()], ..request(candidate.clone()) }, "cli:ada").await.unwrap();
    assert_eq!(r.recall.sources, BTreeMap::from([("operator".to_string(), 1), ("recorded".to_string(), 1), ("suite".to_string(), 1)]));
    assert_eq!((r.recall.probes, r.recall.errors), (3, 0));
    // Every probe returned the labelled record now, and none would under the candidate.
    assert_eq!((r.recall.changed, r.recall.dropped, r.recall.added), (3, 3, 0));
    for d in &r.recall.differences {
        assert_eq!((d.dropped.as_slice(), d.added.len(), d.subject.as_deref()), (&[vault.id][..], 0, Some(SUBJECT)), "{}", d.source);
        assert_eq!(d.returned_before, d.returned_after + 1);
    }
    let by_source = |s: &str| r.recall.differences.iter().find(|d| d.source == s).unwrap();
    assert_eq!(by_source("operator").query.as_deref(), Some(operator));
    // A recorded query is someone's words, named by its recall, and so may a suite's question
    // be: shown only when asked.
    assert!(by_source("suite").query.is_none());
    assert!(by_source("recorded").query.is_none() && by_source("recorded").recall_id.is_some());
    // The probes left no explanation, no usage, no read audit and no record behind.
    quiet().await;
    e.usage_flush().await.unwrap();
    assert_eq!(changed(&before, &counts(dir.path())), vec![("mh_audit".to_string(), 1)]);
    assert!(recalled(&e, operator).await.contains(&vault.id), "the running policy still returns it");
    assert!(recalled(&e, operator).await.contains(&office.id));

    let shown = Layers::of(&e).dry_run(T, &PolicyDryRunRequest { show_content: true, ..request(candidate.clone()) }, "cli:ada").await.unwrap();
    for (source, query) in [("recorded", recorded), ("suite", "Where is the registered office of Ana?")] {
        assert!(shown.recall.differences.iter().any(|d| d.source == source && d.query.as_deref() == Some(query)), "{source}");
    }
    assert_eq!(audits(&e, "policy.dry_run").await.pop().unwrap()["queries_shown"], true);
    // An authenticated caller is shown its own query alone, with `memory:read` and all.
    let as_with = |scopes: &[&str]| Identity {
        scopes: scopes.iter().map(|s| s.to_string()).collect(),
        principal: Principal::new("admin:proposer", T, PrincipalKind::Admin, "test"),
        user: None,
        key_id: None,
        expires_at: None,
        via: Via::Key,
    };
    let asked = PolicyDryRunRequest { queries: vec![operator.into()], show_content: true, ..request(candidate.clone()) };
    let r = Layers::dry_run_for(&e.caller(as_with(&[perm::POLICY_PROPOSE, perm::READ])), &asked).await.unwrap();
    assert_eq!(r.recall.differences.len(), 3 + usize::from(r.recall.sources["recorded"] > 1), "{:?}", r.recall);
    for d in &r.recall.differences {
        assert_eq!((d.query.is_some(), d.recall_id), (d.source == "operator", None), "{d:?}");
        assert_eq!((d.dropped.as_slice(), d.withheld, d.subject.as_deref()), (&[vault.id][..], 0, Some(SUBJECT)), "{d:?}");
    }
    // An auditor may read the explanation of any recall, so it is told which recall it is.
    let r = Layers::dry_run_for(&e.caller(as_with(&[perm::POLICY_PROPOSE, perm::AUDIT])), &request(candidate.clone())).await.unwrap();
    assert!(r.recall.differences.iter().filter(|d| d.source == "recorded").all(|d| d.recall_id.is_some() && d.query.is_none()), "{:?}", r.recall);
    // One that may read no memory is told how much differs, and neither which records nor of whom.
    let r = Layers::dry_run_for(&e.caller(as_with(&[perm::POLICY_PROPOSE])), &request(candidate.clone())).await.unwrap();
    assert!(r.recall.dropped > 0 && !r.recall.differences.is_empty(), "{:?}", r.recall);
    for d in &r.recall.differences {
        assert_eq!((d.dropped.len(), d.withheld, d.subject.as_deref()), (0, 1, None), "{d:?}");
    }

    // A candidate that only tunes ranking drops nothing; the same records come back.
    let tuned = Layers::of(&e).dry_run(T, &PolicyDryRunRequest { queries: vec![operator.into()], ..request(spec("", "[ranking]\ndefault_k = 1")) }, "cli:ada").await.unwrap();
    assert!(tuned.recall.dropped >= 1 && tuned.recall.added == 0, "k = 1 returns fewer: {:?}", tuned.recall);
}

/// An embedder that runs an erasure while it embeds one text, and notes what it was sent.
struct Interrupted {
    inner: HashEmbedder,
    at: &'static str,
    engine: Mutex<Option<Engine>>,
    sent: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl Embedder for Interrupted {
    fn id(&self) -> &str {
        &self.inner.id
    }
    fn dim(&self) -> usize {
        self.inner.dim
    }
    async fn embed(&self, texts: &[String], kind: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
        self.sent.lock().unwrap().extend(texts.iter().cloned());
        if texts.iter().any(|t| t.contains(self.at)) {
            let engine = self.engine.lock().unwrap().take();
            if let Some(e) = engine {
                e.forget_by(ForgetRequest { tenant: Some(T.into()), subject: Some(SUBJECT.into()), actor: Some("cli".into()), ..Default::default() }).await?;
            }
        }
        self.inner.embed(texts, kind).await
    }
}

/// A recorded query that is erased while the dry run waits to ask it is not asked, and so not
/// sent to an embedder again.
#[tokio::test]
async fn a_recall_erased_meanwhile_is_not_asked_again() {
    let (operator, recorded) = ("Who signs for the harbour office?", "Which papers of the office lease are in the vault?");
    let dir = tempfile::tempdir().unwrap();
    let embedder = Arc::new(Interrupted { inner: HashEmbedder::new(DIM), at: operator, engine: Mutex::new(None), sent: Mutex::new(vec![]) });
    let e = engine_on(dir.path(), embedder.clone(), |_| {}).await;
    caller(&e, BOT).await.remember(write(MemoryKind::Semantic, "Ana keeps the lease of her office in the vault.", &[])).await.unwrap();
    recalled(&e, recorded).await;
    quiet().await;
    let ask = PolicyDryRunRequest { queries: vec![operator.into()], ..request(spec("", "[ranking]\nrecency_weight = 0.2")) };
    // Nothing is erased: both are asked.
    let r = Layers::of(&e).dry_run(T, &ask, "cli:ada").await.unwrap();
    assert_eq!((r.recall.sources.get("recorded"), r.recall.probes), (Some(&1), 2));
    // The erasure comes while the operator's query, asked first, is embedded.
    *embedder.engine.lock().unwrap() = Some(e.clone());
    embedder.sent.lock().unwrap().clear();
    let ask = PolicyDryRunRequest { queries: vec![format!("{operator} And since when?")], ..ask };
    let r = Layers::of(&e).dry_run(T, &ask, "cli:ada").await.unwrap();
    assert!(embedder.engine.lock().unwrap().is_none(), "the erasure ran");
    assert_eq!((r.recall.sources.get("recorded"), r.recall.probes), (None, 1));
    assert!(r.coverage.skipped.iter().any(|s| s.contains("1 recorded recalls were erased")), "{:?}", r.coverage.skipped);
    assert!(!embedder.sent.lock().unwrap().iter().any(|t| t.contains(recorded)));
}

/// A sampled record that is erased while the dry run asks its probes is neither named nor shown.
#[tokio::test]
async fn a_record_erased_meanwhile_is_not_in_the_report() {
    let operator = "Who signs for the harbour office?";
    let dir = tempfile::tempdir().unwrap();
    let embedder = Arc::new(Interrupted { inner: HashEmbedder::new(DIM), at: operator, engine: Mutex::new(None), sent: Mutex::new(vec![]) });
    let e = engine_on(dir.path(), embedder.clone(), |_| {}).await;
    let id = caller(&e, BOT).await.remember(write(MemoryKind::Document, "Ana keeps the lease of her office in the vault.", &[])).await.unwrap().id;
    let candidate = spec("", "[memory_types]\nallowed = [\"semantic\", \"episodic\", \"working\"]");
    let ask = |q: &str| PolicyDryRunRequest { queries: vec![q.into()], show_content: true, ..request(candidate.clone()) };
    let r = Layers::of(&e).dry_run(T, &ask(operator), "cli:ada").await.unwrap();
    assert_eq!((r.writes.changes[0].sample[0].id, r.writes.changes[0].sample[0].content.is_some()), (id, true));
    *embedder.engine.lock().unwrap() = Some(e.clone());
    // Another text, so that it is embedded and not taken from the cache.
    let r = Layers::of(&e).dry_run(T, &ask(&format!("{operator} And since when?")), "cli:ada").await.unwrap();
    assert!(embedder.engine.lock().unwrap().is_none(), "the erasure ran");
    assert_eq!((r.writes.changes[0].count, r.writes.changes[0].sample.len()), (1, 0), "counted, as it was read");
    assert!(audits(&e, "policy.dry_run").await.pop().unwrap().get("content_shown").is_none());
}

/// A reranker that keeps the order and notes the texts it was sent.
#[derive(Default)]
struct Noting(Mutex<Vec<String>>);

#[async_trait::async_trait]
impl Reranker for Noting {
    fn id(&self) -> &str {
        "fake:noting"
    }
    async fn rerank(&self, _query: &str, docs: &[String]) -> anyhow::Result<Vec<f32>> {
        self.0.lock().unwrap().extend(docs.iter().cloned());
        Ok((0..docs.len()).map(|i| -(i as f32)).collect())
    }
}

/// The probes of an authenticated caller's dry run send no record to a reranker, which the
/// caller may not be able to read; the operator's do, as a live recall does.
#[tokio::test]
async fn a_callers_dry_run_sends_no_record_to_a_reranker() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine_with(dir.path(), |cfg| cfg.rerank.enabled = true).await;
    let reranker = Arc::new(Noting::default());
    e.reranker = Some(reranker.clone());
    let bot = caller(&e, BOT).await;
    for text in ["The harbour office opens at nine.", "The harbour office closes at five."] {
        bot.remember(write(MemoryKind::Semantic, text, &["hr"])).await.unwrap();
    }
    // Recorded, so that a probe of each source is asked.
    recalled(&e, "When is the harbour office open?").await;
    quiet().await;
    let ask = PolicyDryRunRequest { queries: vec!["harbour office hours".into()], ..request(spec("", "[ranking]\ndefault_k = 1")) };
    let sent = || std::mem::take(&mut *reranker.0.lock().unwrap()).len();
    sent();
    let mut p = Principal::new("admin:proposer", T, PrincipalKind::Admin, "test");
    p.denied_labels = vec!["hr".into()];
    let who = Identity { scopes: vec![perm::POLICY_PROPOSE.to_string()], principal: p, user: None, key_id: None, expires_at: None, via: Via::Key };
    let r = Layers::dry_run_for(&e.caller(who), &ask).await.unwrap();
    assert_eq!((r.recall.probes, r.recall.errors, sent()), (2, 0, 0));
    assert!(r.recall.dropped > 0, "both records were found");
    assert!(r.coverage.notes.iter().any(|n| n.contains("not reranked")));
    let r = Layers::of(&e).dry_run(T, &ask, "cli:ada").await.unwrap();
    assert!(sent() > 0 && !r.coverage.notes.iter().any(|n| n.contains("not reranked")));
}

/// The dry runs only inform where a version or a layer's status is read or proposed: an audit
/// log that cannot be read is said there, and refuses only an approval that requires one.
#[tokio::test]
async fn unread_dry_runs_hide_no_version() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine_with(dir.path(), |cfg| asks_for_one(cfg, "require_dry_run = true")).await;
    let layers = Layers::of(&e);
    layers.dry_run(T, &request(spec("", "[ranking]\nrecency_weight = 0.2")), "cli:ada").await.unwrap();
    let raw = rusqlite::Connection::open(dir.path().join("memhouse.db")).unwrap();
    raw.execute("UPDATE mh_audit SET at = 'broken' WHERE action = 'policy.dry_run'", []).unwrap();
    assert!(layers.dry_run_of(T, "any").await.is_err(), "the log cannot be read");
    for scope in ["", "team = \"support\""] {
        let s = spec(scope, "[ranking]\nrecency_weight = 0.2");
        let v = layers.propose(T, &s, "cli:ada", None).await.unwrap();
        assert!(v.dry_run.is_none() && v.dry_runs_unread);
        let version = v.record.version;
        assert!(layers.version(T, version).await.unwrap().dry_runs_unread);
        let status = layers.status(T, &s.layer()).await.unwrap();
        assert!(status.dry_runs_unread && status.status.specs.iter().any(|r| r.version == version));
        assert!(layers.approve(T, version, "Dana", false).await.is_err());
    }
}

/// The recalls a dry run asks leave the live counters as they are, those inside the recall
/// path too: a recorded recall of a session reads that session's working memory.
#[tokio::test]
async fn a_dry_run_counts_no_recall_of_its_own() {
    use memhouse_core::metrics::counter;
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let bot = caller(&e, BOT).await;
    bot.remember(write(MemoryKind::Semantic, "Ana keeps her registered office in Lisbon.", &[])).await.unwrap();
    let session = Scope { session: Some("s-1".into()), ..Default::default() };
    let reads = || counter("memhouse_working_cache_total", &[("outcome", "hit")]) + counter("memhouse_working_cache_total", &[("outcome", "miss")]);
    let before = reads();
    bot.recall(RecallRequest { subject: Some(SUBJECT.into()), query: "Where is the office?".into(), scope: Some(session), ..Default::default() }).await.unwrap();
    let live = reads();
    assert!(live > before, "the live recall is counted");
    quiet().await;
    let r = Layers::of(&e).dry_run(T, &request(spec("", "[ranking]\nrecency_weight = 0.2")), "cli:ada").await.unwrap();
    assert_eq!((r.recall.sources.get("recorded"), r.recall.errors), (Some(&1), 0));
    assert_eq!(reads(), live);
}

/// A team's candidate is evaluated on its own traffic: the records its principals wrote, as
/// the principals are now. The rest of the window is counted as another layer's.
#[tokio::test]
async fn a_layers_candidate_is_held_to_its_own_traffic() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let (bot, other) = (caller(&e, BOT).await, caller(&e, OTHER).await);
    let mine = bot.remember(write(MemoryKind::Document, "The support handbook lists the escalation contacts.", &[])).await.unwrap();
    bot.remember(write(MemoryKind::Semantic, "Ana keeps her registered office in Lisbon.", &[])).await.unwrap();
    other.remember(write(MemoryKind::Document, "The sales playbook lists the discount bands.", &[])).await.unwrap();
    e.remember(RememberRequest { actor: Some("cli".into()), ..write(MemoryKind::Document, "The operator's own note on the rollout.", &[]) }).await.unwrap();
    let no_documents = "[memory_types]\nallowed = [\"semantic\", \"preference\", \"episodic\", \"working\"]";

    let team = Layers::of(&e).dry_run(T, &request(spec("team = \"support\"", no_documents)), "cli:ada").await.unwrap();
    assert_eq!(team.layer, "team:support");
    assert!(team.candidate.starts_with("layers-"), "{}", team.candidate);
    let c = &team.coverage;
    assert_eq!((c.records_read, c.records_examined, c.records_other_layers), (4, 2, 2));
    let refused = &team.writes.changes[0];
    assert_eq!((refused.class.as_str(), refused.count, refused.sample[0].id), ("kind", 1, mine.id));

    let agent = Layers::of(&e).dry_run(T, &request(spec("agent = \"agent:sales-bot\"", no_documents)), "cli:ada").await.unwrap();
    assert_eq!((agent.layer.as_str(), agent.coverage.records_examined, agent.writes.would_refuse), ("agent:agent:sales-bot", 1, 1));

    // The tenant's candidate is everyone's: all three documents.
    let org = Layers::of(&e).dry_run(T, &request(spec("", no_documents)), "cli:ada").await.unwrap();
    assert_eq!((org.coverage.records_examined, org.coverage.records_other_layers, org.writes.would_refuse), (4, 0, 3));

    // Under an active team layer, the tenant's candidate is compared with what each writer
    // runs under: the team already refuses documents, so only the other two change.
    let v = Layers::of(&e).propose(T, &spec("team = \"support\"", no_documents), "cli:ada", None).await.unwrap().record.version;
    Layers::of(&e).approve(T, v, "Dana", false).await.unwrap();
    let org = Layers::of(&e).dry_run(T, &request(spec("", no_documents)), "cli:ada").await.unwrap();
    assert_eq!((org.coverage.records_examined, org.writes.would_refuse), (4, 2));
    // A layer that would loosen the one above it does not compile: an error, and no event.
    let events = audits(&e, "policy.dry_run").await.len();
    let loosen = spec("team = \"support\"", "[write_gate]\nmax_content_chars = 1000000");
    assert!(format!("{:#}", Layers::of(&e).dry_run(T, &request(loosen), "cli:ada").await.unwrap_err()).contains("does not compile"));
    assert_eq!(audits(&e, "policy.dry_run").await.len(), events);
}

/// The window, the record limit and the probe limit are bounds: values outside them are
/// refused, and what a bound cut short is said in the report.
#[tokio::test]
async fn the_bounds_hold_and_say_what_they_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let bot = caller(&e, BOT).await;
    for city in ["Lisbon", "Porto", "Braga", "Faro", "Coimbra"] {
        bot.remember(write(MemoryKind::Document, &format!("The branch office in {city} keeps its own ledger."), &[])).await.unwrap();
    }
    let candidate = spec("", "[memory_types]\nallowed = [\"semantic\", \"episodic\", \"working\"]");
    let r = Layers::of(&e).dry_run(T, &PolicyDryRunRequest { limit: Some(2), ..request(candidate.clone()) }, "cli:ada").await.unwrap();
    assert_eq!((r.coverage.records_read, r.coverage.limit, r.writes.would_refuse), (2, 2, 2));
    assert!(r.coverage.skipped.iter().any(|s| s.contains("the limit of 2 was reached")), "{:?}", r.coverage.skipped);
    let queries: Vec<String> = ["ledger", "branch office", "Porto"].iter().map(|q| q.to_string()).collect();
    let r = Layers::of(&e).dry_run(T, &PolicyDryRunRequest { queries: queries.clone(), max_probes: Some(2), ..request(candidate.clone()) }, "cli:ada").await.unwrap();
    assert_eq!(r.recall.probes, 2);
    assert!(r.coverage.skipped.iter().any(|s| s.contains("the limit of 2 left out 1 of the operator's")), "{:?}", r.coverage.skipped);
    // A window that ends before the records: nothing is read, and the report says it has
    // nothing to say.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let r = Layers::of(&e).dry_run(T, &PolicyDryRunRequest { since_secs: Some(1), ..request(candidate.clone()) }, "cli:ada").await.unwrap();
    assert_eq!((r.coverage.records_read, r.outcome), (0, DryRunOutcome::NoEvidence));
    assert!(r.text().contains("says nothing about the candidate and is not a pass"));
    for bad in [
        PolicyDryRunRequest { since_secs: Some(0), ..request(candidate.clone()) },
        PolicyDryRunRequest { since_secs: Some(91 * 86_400), ..request(candidate.clone()) },
        PolicyDryRunRequest { limit: Some(20_001), ..request(candidate.clone()) },
        PolicyDryRunRequest { max_probes: Some(201), ..request(candidate.clone()) },
        PolicyDryRunRequest { budget_secs: Some(901), ..request(candidate.clone()) },
        PolicyDryRunRequest { queries: vec!["q".into(); 101], ..request(candidate.clone()) },
        PolicyDryRunRequest { queries: vec![" ".into()], ..request(candidate.clone()) },
    ] {
        assert!(Layers::of(&e).dry_run(T, &bad, "cli:ada").await.is_err());
    }
}

/// A replay's error may quote a question of the suite: only the operator that asks for content
/// is shown it.
#[tokio::test]
async fn an_error_of_the_gate_quotes_no_question() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let question = "What did Ana say about the harbour?";
    let suite: Suite = serde_json::from_value(serde_json::json!({
        "format": 2, "name": "code", "conversations": [{ "id": "a", "sessions": [{
            "turns": [{ "say": "Ana keeps her registered office in Lisbon.", "key": "office" }],
            "ask": [{ "q": question, "key": "office", "touch": "src/none.rs" }]
        }] }]
    }))
    .unwrap();
    e.eval_suite_put(T, &suite, "cli:ada").await.unwrap();
    let ask = |show_content| PolicyDryRunRequest { show_content, ..PolicyDryRunRequest::new(spec("", "[ranking]\nrecency_weight = 0.2")) };
    let mut p = Principal::new("admin:proposer", T, PrincipalKind::Admin, "test");
    p.can_commit = true;
    let c = e.caller(Identity { scopes: p.kind.permissions(), principal: p, user: None, key_id: None, expires_at: None, via: Via::Key });
    for (r, quoted) in [
        (Layers::of(&e).dry_run(T, &ask(true), "cli:ada").await.unwrap(), true),
        (Layers::of(&e).dry_run(T, &ask(false), "cli:ada").await.unwrap(), false),
        (Layers::dry_run_for(&c, &ask(true)).await.unwrap(), false),
    ] {
        let why = r.gate.reason.clone().unwrap();
        assert_eq!((r.gate.status.as_str(), why.contains(question)), ("error", quoted), "{why}");
        assert!(quoted || !serde_json::to_string(&r).unwrap().contains(question));
    }
}

/// The regression gate of an approval runs for the candidate and is not recorded as a run; a
/// tenant with neither traffic nor suites gets a report that is not a pass.
#[tokio::test]
async fn the_gate_runs_as_at_approval_and_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path()).await;
    let empty = Layers::of(&e).dry_run(T, &PolicyDryRunRequest::new(spec("", "[ranking]\nrecency_weight = 0.2")), "cli:ada").await.unwrap();
    assert_eq!((empty.outcome, empty.gate.status.as_str()), (DryRunOutcome::NoEvidence, "not_run"));
    assert_eq!(empty.gate.reason.as_deref(), Some("the tenant has no evaluation suite"));

    e.eval_suite_put(T, &suite(), "cli:ada").await.unwrap();
    let running = e.policy_for(T).await.unwrap().version.clone();
    quiet().await;
    let before = counts(dir.path());
    // Under a policy that forbids facts nothing of the suite is stored: the gate fails.
    let no_facts = spec("", "[memory_types]\nallowed = [\"episodic\", \"working\"]");
    let r = Layers::of(&e).dry_run(T, &PolicyDryRunRequest::new(no_facts.clone()), "cli:ada").await.unwrap();
    let gate = r.gate.report.clone().expect("the gate ran");
    assert_eq!((r.gate.status.as_str(), r.outcome, gate.passed), ("failed", DryRunOutcome::GateFailed, false));
    assert_eq!((gate.before_policy.as_str(), gate.after_policy.as_str()), (running.as_str(), r.candidate.as_str()));
    assert!(gate.findings.iter().any(|f| f.metric == "storage_f1" && !f.passed));
    assert!(r.text().contains("regression gate failed"));
    // No run was recorded, nothing of the tenant changed, and no scratch tenant is left; the
    // replays leave what every replay leaves (see `docs/policy.md`).
    quiet().await;
    assert!(e.store.eval_runs(T, None, 50).await.unwrap().is_empty());
    let after = counts(dir.path());
    let left: Vec<String> = changed(&before, &after).into_iter().map(|(t, _)| t).collect();
    // What a replay's scratch tenants leave: the note of which are open, the candidate's compiled body, their erasure
    // (ledger, deletion request, audit events under their own names), the embedding cache and
    // the keyword index's own bookkeeping.
    let of_a_replay = ["mh_meta", "mh_audit", "mh_policy", "mh_deletion_ledger", "mh_deletion_request", "mh_embed_cache"];
    for t in &left {
        assert!(of_a_replay.contains(&t.as_str()) || t.starts_with("mh_memory_fts_"), "a dry run with the gate changed {t}: {left:?}");
    }
    for t in ["mh_memory", "mh_eval_run", "mh_eval_suite", "mh_policy_spec", "mh_policy_activation", "mh_recall", "mh_intake"] {
        assert_eq!(after[t], before[t], "{t}");
    }
    let raw = rusqlite::Connection::open(dir.path().join("memhouse.db")).unwrap();
    for t in ["mh_deletion_ledger", "mh_deletion_request"] {
        let own: i64 = raw.query_row(&format!("SELECT count(*) FROM {t} WHERE tenant = ?1"), [T], |r| r.get(0)).unwrap();
        assert_eq!(own, 0, "{t} holds a row of the tenant itself");
    }
    assert_eq!(audits(&e, "policy.dry_run").await.len(), 2);
    assert_eq!(e.store.audit_log(T, 1000).await.unwrap().len(), 3, "the suite, and the two dry runs");
    assert_eq!(e.policy_for(T).await.unwrap().version, running);

    // An approval's gate decides the same on the same spec.
    let v = Layers::of(&e).propose(T, &no_facts, "cli:ada", None).await.unwrap().record.version;
    let refused = format!("{:#}", Layers::of(&e).approve(T, v, "Dana", false).await.unwrap_err());
    assert!(refused.contains("regression gate failed"), "{refused}");
    let at_approval = audits(&e, "policy.refuse").await.pop().unwrap();
    assert_eq!(at_approval["gate"]["findings"], serde_json::to_value(&gate.findings).unwrap());

    // A candidate that tunes ranking passes, and with `gate: false` no suite is replayed.
    let fine = spec("", "[ranking]\nrecency_weight = 0.2");
    let r = Layers::of(&e).dry_run(T, &PolicyDryRunRequest::new(fine.clone()), "cli:ada").await.unwrap();
    assert_eq!((r.gate.status.as_str(), r.outcome), ("passed", DryRunOutcome::Evaluated));
    assert_eq!(Layers::of(&e).dry_run(T, &request(fine), "cli:ada").await.unwrap().gate.reason.as_deref(), Some("the request left the gate out"));

    // A caller is told whether the gate passed, and the suites' metrics with `ops:read` alone.
    for (scopes, shown) in [(vec![perm::POLICY_PROPOSE], false), (vec![perm::POLICY_PROPOSE, perm::OPS], true)] {
        let who = Identity {
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            principal: Principal::new("admin:proposer", T, PrincipalKind::Admin, "test"),
            user: None,
            key_id: None,
            expires_at: None,
            via: Via::Key,
        };
        let r = Layers::dry_run_for(&e.caller(who), &PolicyDryRunRequest::new(no_facts.clone())).await.unwrap();
        assert_eq!((r.gate.status.as_str(), r.outcome, r.gate.report.is_some()), ("failed", DryRunOutcome::GateFailed, shown));
        assert_eq!(serde_json::to_string(&r).unwrap().contains("storage_f1"), shown);
    }
}

/// `[extensions.policy_layers]` as the configuration file says it.
fn asks_for_one(cfg: &mut Config, extra: &str) {
    cfg.extensions = toml::from_str::<Config>(&format!("[extensions.policy_layers]\n{extra}")).unwrap().extensions;
}

/// A proposal shows the newest dry run of its spec, and where the configuration asks for one
/// an approval without a recent dry run of the same spec is refused: of the tenant's policy, by
/// whichever way it is approved, and of a layer.
#[tokio::test]
async fn a_proposal_carries_its_dry_run_and_an_approval_may_require_one() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine_with(dir.path(), |cfg| asks_for_one(cfg, "require_dry_run = true")).await;
    let layers = Layers::of(&e);
    caller(&e, BOT).await.remember(write(MemoryKind::Document, "The support handbook lists the escalation contacts.", &[])).await.unwrap();
    for (n, scope) in ["", "team = \"support\""].into_iter().enumerate() {
        let s = spec(scope, "[memory_types]\nallowed = [\"semantic\", \"episodic\", \"working\"]");
        let v = layers.propose(T, &s, "cli:ada", None).await.unwrap();
        let version = v.record.version;
        assert!(v.dry_run.is_none());
        let refused = format!("{:#}", layers.approve(T, version, "Dana", false).await.unwrap_err());
        assert!(refused.contains("it has no dry run") && refused.contains("require_dry_run"), "{refused}");
        if n == 0 {
            // The open source command asks the same.
            assert!(format!("{:#}", e.policy_approve(T, version, "Dana").await.unwrap_err()).contains("it has no dry run"));
        }
        let reject = audits(&e, "policy.reject").await.pop().unwrap();
        assert_eq!((reject["reason"].as_str(), reject["version"].as_u64()), (Some("no_dry_run"), Some(version as u64)));
        // A dry run of another spec does not count.
        layers.dry_run(T, &request(spec(scope, "[ranking]\nrecency_weight = 0.2")), "cli:ada").await.unwrap();
        assert!(layers.approve(T, version, "Dana", false).await.is_err());

        let r = layers.dry_run(T, &request(s.clone()), "cli:ada").await.unwrap();
        assert_eq!(r.spec_hash, v.record.spec_hash);
        let shown = layers.version(T, version).await.unwrap().dry_run.unwrap();
        assert_eq!((shown.by.as_str(), shown.records_examined, shown.records_changed), ("cli:ada", 1, 1 - n), "{shown:?}");
        let status = layers.status(T, &s.layer()).await.unwrap();
        assert_eq!(status.dry_runs.get(&version), Some(&shown));
        // Dry runs of other specs since, more than are read at a time, do not hide it.
        for i in 0..501 {
            e.store.audit("cli:ada", "policy.dry_run", T, None, None, serde_json::json!({ "spec_hash": format!("other-{i}") })).await.unwrap();
        }
        assert_eq!(layers.version(T, version).await.unwrap().dry_run.as_ref(), Some(&shown));
        assert_eq!(layers.status(T, &s.layer()).await.unwrap().dry_runs.get(&version), Some(&shown));
        layers.approve(T, version, "Dana", false).await.unwrap();
    }

    // One that is too old is asked for again, and settings that can't be read refuse too.
    for (extra, why) in [("require_dry_run = true\ndry_run_max_age_secs = 0", "s old"), ("require_dryrun = true", "can't be read")] {
        let dir = tempfile::tempdir().unwrap();
        let e = engine_with(dir.path(), |cfg| asks_for_one(cfg, extra)).await;
        let layers = Layers::of(&e);
        let s = spec("", "[ranking]\nrecency_weight = 0.2");
        layers.dry_run(T, &request(s.clone()), "cli:ada").await.unwrap();
        let v = layers.propose(T, &s, "cli:ada", None).await.unwrap().record.version;
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let refused = format!("{:#}", layers.approve(T, v, "Dana", false).await.unwrap_err());
        assert!(refused.contains(why), "{refused}");
    }
}

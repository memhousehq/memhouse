// SPDX-License-Identifier: Apache-2.0
//! Commitments held until fulfilled, and the org partition, through the engine on the Lite
//! store (G24 part 5; TPL-02, TR-TPL-05): a commitment written under the policy's hold is a
//! candidate with a due date whoever writes it; no review fulfils it; a connector event
//! settles what names its object, within what the one who settles may write; the pass expires
//! what is due; recall says what each commitment is; and a recall for a customer also reads
//! the organisation's knowledge when its caller may. The same properties run on Postgres in
//! the governance suite (`support_checks.rs`).

use memhouse_conformance::fakes::HashEmbedder;
use memhouse_core::caller::Caller;
use memhouse_core::commitment::{self, CommitmentRef, CommitmentState, Outcome, ProviderFence, SettleRequest, Settlement};
use memhouse_core::identity::{Identity, Principal, PrincipalKind, Via};
use memhouse_core::policy::parse_spec;
use memhouse_core::types::{
    Memory, MemoryKind, MemoryStatus, RecallRequest, RememberRequest, RememberResult, RenderFormat, RetrievalMode, ReviewAction, ReviewRequest, ReviseRequest, Scope, Structured,
};
use memhouse_core::{Config, Engine, Store};
use memhouse_store_sqlite::SqliteStore;
use serde_json::json;
use std::sync::Arc;

const T: &str = "acme";
const DIM: usize = 16;
const CUSTOMER: &str = "zendesk:user:7001";
const HOLD: &str = "[types.commitment]\nhold_until_fulfilled = true\ndefault_due_days = 7";

async fn engine(dir: &std::path::Path, policy: Option<&str>) -> Engine {
    let store = SqliteStore::open(&dir.join("memhouse.db"), "").unwrap();
    let embedder = Arc::new(HashEmbedder::new(DIM));
    store.migrate(DIM, &embedder.id).await.unwrap();
    let mut cfg = Config::default();
    cfg.embedding.dim = DIM;
    cfg.memory.tenant = T.into();
    let e = Engine::new(Arc::new(store), embedder, None, cfg);
    if let Some(extra) = policy {
        activate(&e, extra).await;
    }
    e
}

async fn activate(e: &Engine, extra: &str) {
    let spec = parse_spec(&format!("name = \"t\"\n[scope]\ntenant = \"{T}\"\n{extra}")).unwrap();
    let v = e.policy_propose(T, &spec, "cli:ada", None).await.unwrap().version;
    e.policy_approve(T, v, "Dana").await.unwrap();
}

fn promise(subject: &str, content: &str, commitment: serde_json::Value) -> RememberRequest {
    RememberRequest {
        tenant: Some(T.into()),
        subject: Some(subject.into()),
        content: content.into(),
        kind: Some(MemoryKind::Commitment),
        metadata: Some(json!({ "commitment": commitment })),
        wait: true,
        ..Default::default()
    }
}

async fn get(e: &Engine, id: uuid::Uuid) -> Memory {
    e.store.get(T, id).await.unwrap().expect("the record is stored")
}

async fn stored(e: &Engine, r: &RememberResult) -> Memory {
    get(e, r.id).await
}

fn past(days: i64) -> String {
    commitment::stamp(chrono::Utc::now() - chrono::Duration::days(days))
}

fn ahead(days: i64) -> String {
    commitment::stamp(chrono::Utc::now() + chrono::Duration::days(days))
}

async fn agent(e: &Engine, id: &str, subjects: &[&str], can_commit: bool) -> Caller {
    let mut p = Principal::new(id, T, PrincipalKind::Agent, "test");
    p.subjects = subjects.iter().map(|s| s.to_string()).collect();
    p.can_commit = can_commit;
    e.store.principal_put(&p).await.unwrap();
    e.caller(Identity { scopes: PrincipalKind::Agent.permissions(), principal: p, user: None, key_id: None, expires_at: None, via: Via::Key })
}

fn admin(e: &Engine) -> Caller {
    e.caller(Identity::operator(&e.cfg, "dana"))
}

async fn audits(e: &Engine, action: &str) -> Vec<memhouse_core::types::AuditEvent> {
    let mut all: Vec<_> = e.store.audit_log(T, 10_000).await.unwrap().into_iter().filter(|a| a.action == action).collect();
    all.sort_by_key(|a| a.id);
    all
}

fn says(r: anyhow::Result<impl std::fmt::Debug>, what: &str) -> String {
    let e = format!("{:#}", r.expect_err("it was not refused"));
    assert!(e.contains(what), "{e}");
    e
}

fn ticket(id: &str) -> CommitmentRef {
    CommitmentRef::new("zendesk", "ticket", id)
}

fn report(reference: CommitmentRef, settlement: Option<Settlement>) -> SettleRequest {
    SettleRequest { reference, own_subject: None, home_subject: CUSTOMER.into(), settlement, reason: None, since: None }
}

const FULFILLED: Option<Settlement> = Some(Settlement { outcome: Outcome::Fulfilled, at: None });

async fn settle(_: &Engine, who: &Caller, req: &SettleRequest, fence: Option<&ProviderFence>) -> anyhow::Result<commitment::SettleReport> {
    let linked = who.commitments_linked(req).await?;
    who.commitments_settle(req, linked, fence).await
}

#[tokio::test]
async fn a_commitment_is_a_candidate_with_a_due_date_whoever_writes_it() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    // The operator, whose writes commit everywhere else.
    let r = e.remember(promise(CUSTOMER, "We will refund the March invoice.", json!({}))).await.unwrap();
    let m = stored(&e, &r).await;
    assert_eq!((r.status, m.status, m.valid_to, m.expires_at), (MemoryStatus::Candidate, MemoryStatus::Candidate, None, None));
    assert!(r.note.as_deref().is_some_and(|n| n.contains("open commitment") && n.contains("connector")), "{:?}", r.note);
    assert_eq!(commitment::state(&m), Some(CommitmentState::Open));
    let due = commitment::due_at(&m).unwrap();
    let days = (due - m.created_at).num_hours();
    assert!((7 * 24 - 1..=7 * 24).contains(&days), "the default: seven days after the write, got {days} hours");

    // The writer's own due date and reference; what is the server's is dropped.
    let forged = json!({ "due_at": "2031-05-02T10:00:00+02:00", "ref": "zendesk:ticket:3301", "held": false, "fulfilled_at": "2026-01-01T00:00:00Z",
                         "fulfilled_by": { "provider": "zendesk", "object": "ticket", "id": "3301" } });
    let m = stored(&e, &e.remember(promise(CUSTOMER, "We will send a replacement router.", forged)).await.unwrap()).await;
    assert_eq!(m.metadata["commitment"], json!({ "held": true, "due_at": "2031-05-02T08:00:00Z", "ref": { "provider": "zendesk", "object": "ticket", "id": "3301" } }));
    assert_eq!((m.status, commitment::state(&m)), (MemoryStatus::Candidate, Some(CommitmentState::Open)));

    // `valid_to` is read as the due date and does not stay: recall leaves out what is past it.
    let mut w = promise(CUSTOMER, "We will call back about the outage.", json!({}));
    w.metadata = None;
    w.valid_to = Some(chrono::DateTime::parse_from_rfc3339("2031-01-15T17:00:00Z").unwrap().with_timezone(&chrono::Utc));
    let m = stored(&e, &e.remember(w).await.unwrap()).await;
    assert_eq!((m.metadata["commitment"]["due_at"].as_str(), m.valid_to), (Some("2031-01-15T17:00:00Z"), None));

    // A due date in the record's structured form.
    let mut w = promise(CUSTOMER, "We will ship the spare part.", json!({}));
    w.metadata = None;
    w.structured = Some(memhouse_core::types::Structured { record_type: "promise".into(), attrs: json!({ "due_at": "2031-02-01T09:00:00Z", "what": "spare part" }) });
    let m = stored(&e, &e.remember(w).await.unwrap()).await;
    assert_eq!(m.metadata["commitment"]["due_at"], "2031-02-01T09:00:00Z");

    // An agent that commits its writes, and one that only proposes: the same.
    for (id, can_commit) in [("agent:trusted", true), ("agent:proposer", false)] {
        let who = agent(&e, id, &["zendesk:*"], can_commit).await;
        let r = who.remember(promise(CUSTOMER, &format!("{id} promised an upgrade to the Falcon plan."), json!({}))).await.unwrap();
        let m = stored(&e, &r).await;
        assert_eq!((r.status, commitment::state(&m)), (MemoryStatus::Candidate, Some(CommitmentState::Open)), "{id}");
    }

    // What cannot be read is the writer's to correct, and a held commitment is not a revision.
    says(e.remember(promise(CUSTOMER, "We will do it soon.", json!({ "due_at": "soon" }))).await, "due_at");
    says(e.remember(promise(CUSTOMER, "We will do it.", json!({ "ref": "not a reference" }))).await, "ref");
    let mut revision = promise(CUSTOMER, "We will refund the April invoice.", json!({}));
    revision.supersedes = Some(r.id);
    says(e.remember(revision).await, "not written as a revision");

    // Other kinds are what they were, and nothing that happens later commits a promise.
    let fact = e.remember(RememberRequest { kind: Some(MemoryKind::Semantic), ..promise(CUSTOMER, "The customer is on the Starter plan.", json!({})) }).await.unwrap();
    assert_eq!(fact.status, MemoryStatus::Committed);
    let event =
        e.remember(RememberRequest { kind: Some(MemoryKind::Semantic), metadata: None, ..promise(CUSTOMER, "We refunded the March invoice yesterday.", json!({})) }).await.unwrap();
    assert_ne!(event.status, MemoryStatus::Rejected);
    assert_eq!(get(&e, r.id).await.status, MemoryStatus::Candidate, "an event that sounds like the promise does not confirm it");
    let listed = e.list(Some(T.into()), Some(CUSTOMER.into()), Some(vec![MemoryKind::Commitment]), 100, 0, true).await.unwrap();
    assert!(listed.len() >= 6 && listed.iter().all(|m| m.status == MemoryStatus::Candidate && commitment::state(m) == Some(CommitmentState::Open)), "{listed:?}");
}

#[tokio::test]
async fn without_the_hold_a_commitment_commits_and_still_cannot_call_itself_fulfilled() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), None).await;
    let forged = json!({ "held": true, "due_at": "2031-05-02T08:00:00Z", "fulfilled_at": "2026-01-01T00:00:00Z" });
    let r = e.remember(promise(CUSTOMER, "We will refund the March invoice.", forged)).await.unwrap();
    let m = stored(&e, &r).await;
    assert_eq!(r.status, MemoryStatus::Committed);
    assert_eq!(m.metadata["commitment"], json!({ "due_at": "2031-05-02T08:00:00Z" }));
    assert_eq!(commitment::state(&m), None);
    let hits = e.recall(RecallRequest { tenant: Some(T.into()), subject: Some(CUSTOMER.into()), query: "refund March invoice".into(), ..Default::default() }).await.unwrap().hits;
    assert!(hits.iter().any(|h| h.memory.id == r.id) && hits.iter().all(|h| h.commitment.is_none()));
    // The pass has nothing to expire, whatever the due date.
    assert_eq!(e.commitments_expire_due(T, chrono::Utc::now() + chrono::Duration::days(4000), 10).await.unwrap(), 0);
}

#[tokio::test]
async fn a_reviewer_rejects_or_rewords_but_does_not_fulfil() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let dana = admin(&e);
    let r = e.remember(promise(CUSTOMER, "We will refund the March invoice.", json!({ "ref": "zendesk:ticket:10" }))).await.unwrap();
    let why = says(dana.review(ReviewRequest { id: r.id, action: ReviewAction::Commit, reason: None, content: None }).await, "connector");
    assert!(why.contains("manual_fulfilment"), "{why}");
    assert_eq!(commitment::state(&get(&e, r.id).await), Some(CommitmentState::Open));
    let refused = audits(&e, "commitment.refuse").await;
    assert_eq!((refused.len(), refused[0].memory_id, refused[0].actor.as_str()), (1, Some(r.id), dana.who.id()));
    assert!(audits(&e, "memory.admit").await.is_empty());

    // Another wording replaces the record; it is an open commitment still, with its due date
    // and its ticket.
    let reworded = dana
        .review(ReviewRequest { id: r.id, action: ReviewAction::Commit, reason: None, content: Some("We will refund the March invoice in full by bank transfer.".into()) })
        .await
        .unwrap();
    assert_eq!((reworded.status, reworded.rephrased_from), (MemoryStatus::Candidate, Some(r.id)));
    let new = get(&e, reworded.id).await;
    assert_eq!((commitment::state(&new), commitment::reference(&new)), (Some(CommitmentState::Open), Some(ticket("10"))));
    assert_eq!(get(&e, r.id).await.status, MemoryStatus::Rejected);

    // A mistaken one is rejected.
    let out = dana.review(ReviewRequest { id: reworded.id, action: ReviewAction::Reject, reason: Some("promised by mistake".into()), content: None }).await.unwrap();
    assert_eq!(out.status, MemoryStatus::Rejected);
    assert_eq!(commitment::state(&get(&e, reworded.id).await), None);
    assert!(e
        .store
        .list(&memhouse_core::types::ListQuery { tenant: T.into(), subject: Some(CUSTOMER.into()), include_inactive: true, limit: 100, ..Default::default() })
        .await
        .unwrap()
        .iter()
        .all(|m| m.kind != MemoryKind::Commitment || m.status != MemoryStatus::Committed));
}

#[tokio::test]
async fn where_the_policy_allows_it_a_reviewer_fulfils_and_the_record_says_who() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some("[types.commitment]\nhold_until_fulfilled = true\nmanual_fulfilment = true")).await;
    let dana = admin(&e);
    let r = e.remember(promise(CUSTOMER, "We will refund the March invoice.", json!({}))).await.unwrap();
    assert_eq!(r.status, MemoryStatus::Candidate);
    let out = dana.review(ReviewRequest { id: r.id, action: ReviewAction::Commit, reason: None, content: None }).await.unwrap();
    assert_eq!(out.status, MemoryStatus::Committed);
    let m = get(&e, r.id).await;
    assert_eq!(commitment::state(&m), Some(CommitmentState::Fulfilled));
    assert_eq!(m.metadata["commitment"]["fulfilled_by"], json!({ "reviewer": dana.who.id() }));
    assert!(m.metadata.get("held").is_none());
    let fulfilled = audits(&e, "commitment.fulfil").await;
    assert_eq!((fulfilled.len(), fulfilled[0].actor.as_str(), fulfilled[0].memory_id), (1, dana.who.id(), Some(r.id)));
}

#[tokio::test]
async fn a_proposal_under_review_is_accepted_as_a_promise_not_as_done() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(&format!("{HOLD}\n[write_gate]\nadmission = \"review\""))).await;
    let bot = agent(&e, "agent:support-bot", &["zendesk:*"], false).await;
    let r = bot.remember(promise(CUSTOMER, "We will extend the trial by two weeks.", json!({}))).await.unwrap();
    let m = stored(&e, &r).await;
    assert!(commitment::waits_for_review(&m) && commitment::state(&m) == Some(CommitmentState::Open), "{:?}", m.metadata);
    let recall =
        |candidates: bool| RecallRequest { tenant: Some(T.into()), subject: Some(CUSTOMER.into()), query: "trial".into(), include_candidates: candidates, ..Default::default() };
    // Not recalled before a reviewer has seen it, like any proposal.
    assert!(e.recall(recall(false)).await.unwrap().hits.is_empty());
    let out = admin(&e).review(ReviewRequest { id: r.id, action: ReviewAction::Commit, reason: None, content: None }).await.unwrap();
    assert_eq!(out.status, MemoryStatus::Candidate, "accepted as a promise");
    let m = get(&e, r.id).await;
    assert!(!commitment::waits_for_review(&m) && commitment::state(&m) == Some(CommitmentState::Open));
    assert_eq!(audits(&e, "commitment.accept").await.len(), 1);
    let hits = e.recall(recall(false)).await.unwrap().hits;
    assert_eq!((hits.len(), hits[0].memory.id, hits[0].commitment), (1, r.id, Some(CommitmentState::Open)));
    // A second approval is one of an open commitment: refused.
    says(admin(&e).review(ReviewRequest { id: r.id, action: ReviewAction::Commit, reason: None, content: None }).await, "connector");
}

#[tokio::test]
async fn a_connector_event_settles_what_names_its_object_within_the_settlers_subjects() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let provider = agent(&e, "agent:provider-zendesk", &["zendesk:*"], true).await;
    let write = |subject: &'static str, text: &'static str, c: serde_json::Value| {
        let e = e.clone();
        async move { e.remember(promise(subject, text, c)).await.unwrap().id }
    };
    let a = write(CUSTOMER, "We will refund the March invoice.", json!({ "ref": "zendesk:ticket:10" })).await;
    let b = write(CUSTOMER, "We will replace the broken router.", json!({ "ref": "zendesk:ticket:11" })).await;
    let c = write(CUSTOMER, "We will call back next week.", json!({})).await;
    // Kept in a subject the provider's principal may not use.
    let d = write("customer:9", "We will credit the account of the partner.", json!({ "ref": "zendesk:ticket:10" })).await;

    // An open ticket, and one that is no ticket of any commitment, settle nothing.
    assert_eq!(settle(&e, &provider, &report(ticket("10"), None), None).await.unwrap(), Default::default());
    assert_eq!(settle(&e, &provider, &report(ticket("99"), FULFILLED), None).await.unwrap(), Default::default());
    for id in [a, b, c, d] {
        assert_eq!(commitment::state(&get(&e, id).await), Some(CommitmentState::Open));
    }

    // Ticket 10 is solved; the report comes a little later.
    let at = chrono::Utc::now();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let done = settle(&e, &provider, &report(ticket("10"), Some(Settlement { outcome: Outcome::Fulfilled, at: Some(at) })), None).await.unwrap();
    assert_eq!((done.fulfilled, done.cancelled, done.reopened, done.refused), (1, 0, 0, 1));
    let m = get(&e, a).await;
    assert_eq!((m.status, commitment::state(&m)), (MemoryStatus::Committed, Some(CommitmentState::Fulfilled)));
    assert_eq!(m.metadata["commitment"]["fulfilled_by"], json!({ "provider": "zendesk", "object": "ticket", "id": "10" }));
    assert_eq!(m.metadata["commitment"]["fulfilled_at"], commitment::stamp(at));
    let events = audits(&e, "commitment.fulfil").await;
    assert_eq!((events.len(), events[0].actor.as_str(), events[0].memory_id, events[0].subject.as_deref()), (1, "agent:provider-zendesk", Some(a), Some(CUSTOMER)));
    assert_eq!(events[0].detail["fulfilled_by"]["id"], "10");
    // The others are as they were; the one outside its subjects was refused, and that is audited.
    for id in [b, c, d] {
        assert_eq!(commitment::state(&get(&e, id).await), Some(CommitmentState::Open));
    }
    let denied = audits(&e, "access.denied").await;
    assert!(denied.iter().any(|x| x.actor == "agent:provider-zendesk" && x.subject.as_deref() == Some("customer:9")), "{denied:?}");

    // The same event again changes nothing.
    let again = settle(&e, &provider, &report(ticket("10"), FULFILLED), None).await.unwrap();
    assert_eq!((again.fulfilled, again.changed()), (0, 0));
    assert_eq!(audits(&e, "commitment.fulfil").await.len(), 1);
    assert_eq!(get(&e, a).await.metadata["commitment"]["fulfilled_at"], commitment::stamp(at));

    // The ticket is opened again: what it fulfilled stays fulfilled, and says so, once.
    let reopened = settle(&e, &provider, &report(ticket("10"), None), None).await.unwrap();
    assert_eq!((reopened.reopened, reopened.fulfilled), (1, 0));
    let m = get(&e, a).await;
    assert_eq!(commitment::state(&m), Some(CommitmentState::Fulfilled));
    assert!(m.metadata["commitment"]["reopened_at"].is_string());
    assert_eq!(audits(&e, "commitment.reopen").await.len(), 1);
    assert_eq!(settle(&e, &provider, &report(ticket("10"), None), None).await.unwrap().changed(), 0);

    // Ticket 11 is deleted outside: what was promised about it will not be done through it.
    let gone = SettleRequest { reason: Some("object_deleted".into()), ..report(ticket("11"), Some(Settlement { outcome: Outcome::Cancelled, at: None })) };
    assert_eq!(settle(&e, &provider, &gone, None).await.unwrap().cancelled, 1);
    let m = get(&e, b).await;
    assert_eq!((m.status, commitment::state(&m)), (MemoryStatus::Expired, Some(CommitmentState::Expired)));
    assert_eq!(m.metadata["commitment"]["expired_reason"], "object_deleted");
    assert_eq!(m.metadata["commitment"]["cancelled_by"]["id"], "11");
    assert_eq!(audits(&e, "commitment.expire").await[0].detail["reason"], "object_deleted");

    // Without a reference, a commitment is settled only by an object whose own subject it
    // was written in; under a lease that is not held, by nothing.
    let user = SettleRequest { own_subject: Some(CUSTOMER.into()), ..report(CommitmentRef::new("zendesk", "user", "7001"), FULFILLED) };
    let lost = ProviderFence { provider: "zendesk".into(), lease: chrono::Utc::now() };
    says(settle(&e, &provider, &user, Some(&lost)).await, "lease");
    assert_eq!(commitment::state(&get(&e, c).await), Some(CommitmentState::Open), "nothing is written without the lease");
    assert_eq!(settle(&e, &provider, &user, None).await.unwrap().fulfilled, 1);
    assert_eq!(get(&e, c).await.metadata["commitment"]["fulfilled_by"]["object"], "user");
    // D was never the provider's to settle.
    assert_eq!(commitment::state(&get(&e, d).await), Some(CommitmentState::Open));
}

#[tokio::test]
async fn the_pass_expires_what_is_due_and_only_that() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let provider = agent(&e, "agent:provider-zendesk", &["zendesk:*"], true).await;
    let mut due = vec![];
    for (i, days) in [3, 2, 1].into_iter().enumerate() {
        due.push(e.remember(promise(CUSTOMER, &format!("Promise number {i} about another matter {days}."), json!({ "due_at": past(days) }))).await.unwrap().id);
    }
    let later = e.remember(promise(CUSTOMER, "We will review the contract next quarter.", json!({ "due_at": ahead(30) }))).await.unwrap().id;
    // Due long ago, and fulfilled before the pass ran.
    let kept = e.remember(promise(CUSTOMER, "We will refund the March invoice.", json!({ "due_at": past(9), "ref": "zendesk:ticket:10" }))).await.unwrap().id;
    assert_eq!(settle(&e, &provider, &report(ticket("10"), FULFILLED), None).await.unwrap().fulfilled, 1);

    let now = chrono::Utc::now();
    // Bounded: two a call, the longest overdue first.
    assert_eq!(e.commitments_expire_due(T, now, 2).await.unwrap(), 2);
    let states = |ids: Vec<uuid::Uuid>| {
        let e = e.clone();
        async move {
            let mut out = vec![];
            for id in ids {
                out.push(get(&e, id).await.status);
            }
            out
        }
    };
    assert_eq!(states(due.clone()).await, [MemoryStatus::Expired, MemoryStatus::Expired, MemoryStatus::Candidate]);
    assert_eq!(e.commitments_expire_due(T, now, 2).await.unwrap(), 1);
    // Idempotent: nothing is left that is due.
    assert_eq!(e.commitments_expire_due(T, now, 2).await.unwrap(), 0);
    assert_eq!(states(due.clone()).await, [MemoryStatus::Expired; 3]);
    assert_eq!(states(vec![later, kept]).await, [MemoryStatus::Candidate, MemoryStatus::Committed]);
    let m = get(&e, due[0]).await;
    assert_eq!((commitment::state(&m), m.metadata["commitment"]["expired_reason"].as_str()), (Some(CommitmentState::Expired), Some("due")));
    assert!(m.metadata["commitment"]["expired_at"].is_string() && m.metadata.get("held").is_none());
    let events = audits(&e, "commitment.expire").await;
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|x| x.actor == "system" && x.detail["reason"] == "due" && x.memory_id.is_some_and(|id| due.contains(&id))), "{events:?}");
    assert_eq!(commitment::state(&get(&e, kept).await), Some(CommitmentState::Fulfilled), "a fulfilled commitment is not touched");

    // The retention pass is what runs it.
    let overdue = e.remember(promise(CUSTOMER, "We will send the signed form.", json!({ "due_at": past(1) }))).await.unwrap().id;
    let run = e.retention_run(Default::default()).await.unwrap();
    assert_eq!(run.commitments_expired, 1);
    assert_eq!(get(&e, overdue).await.status, MemoryStatus::Expired);
    assert_eq!(e.retention_run(Default::default()).await.unwrap().commitments_expired, 0);
    // An expired commitment is not settled afterwards: the confirmation came too late to be one.
    let late = e.remember(promise(CUSTOMER, "We will fix the login page.", json!({ "due_at": past(1), "ref": "zendesk:ticket:12" }))).await.unwrap().id;
    e.commitments_expire_due(T, chrono::Utc::now(), 10).await.unwrap();
    assert_eq!(settle(&e, &provider, &report(ticket("12"), FULFILLED), None).await.unwrap().changed(), 0);
    assert_eq!(commitment::state(&get(&e, late).await), Some(CommitmentState::Expired));
}

#[tokio::test]
async fn recall_says_what_a_commitment_is() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let provider = agent(&e, "agent:provider-zendesk", &["zendesk:*"], true).await;
    e.remember(RememberRequest { kind: Some(MemoryKind::Semantic), metadata: None, ..promise(CUSTOMER, "The customer runs the Falcon router at two sites.", json!({})) })
        .await
        .unwrap();
    let open = e.remember(promise(CUSTOMER, "We will refund the March invoice.", json!({ "due_at": "2031-03-01T12:00:00Z", "ref": "zendesk:ticket:10" }))).await.unwrap().id;
    let overdue = e.remember(promise(CUSTOMER, "We will send a replacement router.", json!({ "due_at": past(2) }))).await.unwrap().id;
    let cancelled = e.remember(promise(CUSTOMER, "We will visit the second site.", json!({ "ref": "zendesk:ticket:11" }))).await.unwrap().id;
    let done = e.remember(promise(CUSTOMER, "We will reset the admin password of the router.", json!({ "ref": "zendesk:ticket:12" }))).await.unwrap().id;
    e.commitments_expire_due(T, chrono::Utc::now(), 10).await.unwrap();
    settle(&e, &provider, &SettleRequest { reason: Some("object_deleted".into()), ..report(ticket("11"), Some(Settlement { outcome: Outcome::Cancelled, at: None })) }, None)
        .await
        .unwrap();
    settle(&e, &provider, &report(ticket("12"), FULFILLED), None).await.unwrap();

    let ask =
        |query: &str| RecallRequest { tenant: Some(T.into()), subject: Some(CUSTOMER.into()), query: query.into(), render_format: Some(RenderFormat::Plain), ..Default::default() };
    // Whatever is asked, what is promised and not done comes first: open, then overdue.
    let r = e.recall(ask("which router does the customer run")).await.unwrap();
    let ids: Vec<_> = r.hits.iter().map(|h| (h.memory.id, h.commitment, h.memory.status)).collect();
    assert_eq!(ids[0], (open, Some(CommitmentState::Open), MemoryStatus::Candidate), "{ids:?}");
    assert_eq!(ids[1], (overdue, Some(CommitmentState::Expired), MemoryStatus::Expired), "{ids:?}");
    assert!(r.hits.iter().all(|h| h.memory.id != cancelled), "a cancelled commitment is not recalled");
    assert!(r.hits.iter().all(|h| h.commitment != Some(CommitmentState::Fulfilled) || h.memory.id == done));
    let text = r.rendered.unwrap();
    assert!(text.contains("open commitment, due 2031-03-01, not yet fulfilled) We will refund the March invoice."), "{text}");
    assert!(text.contains("overdue commitment, was due ") && text.contains("never confirmed as fulfilled) We will send a replacement router."), "{text}");

    // The fulfilled one is found like any committed memory, and says that it was confirmed.
    let r = e.recall(ask("reset the admin password of the router")).await.unwrap();
    let hit = r.hits.iter().find(|h| h.memory.id == done).expect("the fulfilled commitment is recalled");
    assert_eq!((hit.commitment, hit.memory.status), (Some(CommitmentState::Fulfilled), MemoryStatus::Committed));
    assert!(r.rendered.unwrap().contains("fulfilled commitment, confirmed "));
    for (format, mark) in
        [(RenderFormat::Markdown, "_open commitment, due 2031-03-01"), (RenderFormat::Xml, "commitment=\"open\""), (RenderFormat::Context, "open commitment, due 2031-03-01")]
    {
        let text = e.recall(RecallRequest { render_format: Some(format), ..ask("refund") }).await.unwrap().rendered.unwrap();
        assert!(text.contains(mark), "{format:?}: {text}");
    }
    // A recall of other kinds lists none, and a small one keeps a place for what was asked.
    let facts = e.recall(RecallRequest { kinds: Some(vec![MemoryKind::Semantic]), ..ask("router") }).await.unwrap();
    assert!(facts.hits.iter().all(|h| h.commitment.is_none() && h.memory.kind == MemoryKind::Semantic));
    let two = e.recall(RecallRequest { k: Some(2), ..ask("which router does the customer run") }).await.unwrap();
    assert_eq!(two.hits.len(), 2);
    assert_eq!(two.hits.iter().filter(|h| matches!(h.commitment, Some(CommitmentState::Open | CommitmentState::Expired))).count(), 1, "half of a recall's places at most");
    // Long overdue, it leaves recall; the record and its events stay.
    let mut old = get(&e, overdue).await;
    old.metadata["commitment"]["expired_at"] = json!(past(commitment::OVERDUE_RECALL_DAYS + 1));
    assert!(!commitment::overdue_in_recall(&old, chrono::Utc::now()) && commitment::overdue_in_recall(&get(&e, overdue).await, chrono::Utc::now()));
}

#[tokio::test]
async fn a_recall_for_a_customer_reads_the_org_partition_when_its_caller_may() {
    let dir = tempfile::tempdir().unwrap();
    const KB: &str = "zendesk:help_center:articles";
    let e = engine(dir.path(), Some(&format!("[recall]\norg_subjects = [\"{KB}\"]"))).await;
    let doc = |text: &str, labels: &[&str]| RememberRequest {
        kind: Some(MemoryKind::Document),
        metadata: None,
        labels: labels.iter().map(|l| l.to_string()).collect(),
        ..promise(KB, text, json!({}))
    };
    let article = e.remember(doc("Help-centre article \"Reset the router\": hold the reset button of the router for ten seconds.", &[])).await.unwrap().id;
    let internal = e.remember(doc("Help-centre article \"Router escalation\": escalate router faults to the network team.", &["internal"])).await.unwrap().id;
    let own = e
        .remember(RememberRequest { kind: Some(MemoryKind::Semantic), metadata: None, ..promise("customer:1", "The customer has a Falcon router in the warehouse.", json!({})) })
        .await
        .unwrap()
        .id;
    let ask = |subject: &str| RecallRequest { tenant: Some(T.into()), subject: Some(subject.into()), query: "how to reset the router".into(), render: true, ..Default::default() };

    // The operator: the customer's own memory first, the organisation's after it, marked.
    let r = e.recall(ask("customer:1")).await.unwrap();
    let got: Vec<_> = r.hits.iter().map(|h| (h.memory.id, h.org, h.memory.subject.as_str())).collect();
    assert_eq!(got[0], (own, false, "customer:1"), "{got:?}");
    assert!(got.contains(&(article, true, KB)), "{got:?}");
    assert!(r.rendered.unwrap().contains("organisation knowledge) Help-centre article \"Reset the router\""));
    // A customer with nothing of its own still gets the organisation's knowledge.
    let r = e.recall(ask("customer:2")).await.unwrap();
    assert!(r.hits.iter().any(|h| h.memory.id == article && h.org) && r.hits.iter().all(|h| h.org));
    // The org subject itself is a subject like any other when it is what is asked for.
    let r = e.recall(ask(KB)).await.unwrap();
    assert!(r.hits.iter().any(|h| h.memory.id == article) && r.hits.iter().all(|h| !h.org));
    // One hit asked for: the customer's own.
    let r = e.recall(RecallRequest { k: Some(1), ..ask("customer:1") }).await.unwrap();
    assert_eq!(r.hits.iter().map(|h| h.memory.id).collect::<Vec<_>>(), [own]);

    // A caller who may read the org subject, one who may not, and one who may not read a label.
    let with = agent(&e, "agent:support-bot", &["customer:*", KB], true).await;
    let without = agent(&e, "agent:billing-bot", &["customer:*"], true).await;
    let seen = with.recall(ask("customer:1")).await.unwrap();
    assert!(seen.hits.iter().any(|h| h.memory.id == article && h.org), "{:?}", seen.hits.iter().map(|h| h.memory.id).collect::<Vec<_>>());
    let unseen = without.recall(ask("customer:1")).await.unwrap();
    assert!(unseen.hits.iter().any(|h| h.memory.id == own) && unseen.hits.iter().all(|h| !h.org && h.memory.subject == "customer:1"));
    // Not being let read it is not a refusal of the recall: nothing is audited as denied.
    assert!(audits(&e, "access.denied").await.is_empty());
    let mut p = with.who.principal.clone();
    p.id = "agent:labelled".into();
    p.denied_labels = vec!["internal".into()];
    e.store.principal_put(&p).await.unwrap();
    let labelled = e.caller(Identity { scopes: PrincipalKind::Agent.permissions(), principal: p, user: None, key_id: None, expires_at: None, via: Via::Key });
    let r = labelled.recall(RecallRequest { query: "escalate router faults network team".into(), k: Some(8), ..ask("customer:1") }).await.unwrap();
    assert!(r.hits.iter().all(|h| h.memory.id != internal), "a label the reader is denied is denied in the org partition too");
    let r = with.recall(RecallRequest { query: "escalate router faults network team".into(), k: Some(8), ..ask("customer:1") }).await.unwrap();
    assert!(r.hits.iter().any(|h| h.memory.id == internal));
}

/// The org partition's hits follow the rules of a recall of their own subject: a procedure
/// comes for a task it matches, not as the nearest vector, and a preference that is also set
/// at a narrower scope the reader is in gives way to that one.
#[tokio::test]
async fn org_procedures_and_preferences_follow_their_types_rules() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some("[recall]\norg_subjects = [\"kb\"]")).await;
    let write = async |kind, text: &str, key: Option<&str>, scope: Option<Scope>| {
        let structured = key.map(|k| Structured { record_type: "preference".into(), attrs: json!({ "key": k }) });
        e.remember(RememberRequest { kind: Some(kind), metadata: None, structured, scope, ..promise("kb", text, json!({})) }).await.unwrap().id
    };
    let procedure = write(MemoryKind::Procedural, "Run cargo fmt before each commit of the workspace.", None, None).await;
    let document = write(MemoryKind::Document, "Opening hours of the shop.", None, None).await;
    let ask = |query: &str| RecallRequest { tenant: Some(T.into()), subject: Some("customer:1".into()), query: query.into(), k: Some(4), ..Default::default() };
    let ids = |r: &memhouse_core::types::RecallResult| r.hits.iter().map(|h| h.memory.id).collect::<Vec<_>>();
    // One place, whichever of the two is nearer: never the procedure.
    for query in ["router password", "commit to a delivery date", "opening the box"] {
        assert_eq!(ids(&e.recall(ask(query)).await.unwrap()), [document], "{query}");
    }
    assert_eq!(ids(&e.recall(ask("run cargo fmt on the workspace")).await.unwrap()), [procedure]);

    let team = |t: &str| Some(Scope { team: Some(t.into()), ..Default::default() });
    let broad = write(MemoryKind::Preference, "Answer in English.", Some("language"), None).await;
    let narrow = write(MemoryKind::Preference, "Antworte auf Deutsch.", Some("language"), team("support")).await;
    // By keywords, so that it is the broad one the search finds, and the scope that swaps it.
    let ask = |scope| RecallRequest { mode: Some(RetrievalMode::Keyword), scope, ..ask("answer in English") };
    assert_eq!(ids(&e.recall(ask(team("sales"))).await.unwrap()), [broad]);
    assert_eq!(ids(&e.recall(ask(team("support"))).await.unwrap()), [narrow]);
}

#[tokio::test]
async fn how_commitments_are_held_is_the_tenants_and_only_a_commitments() {
    let spec = |scope: &str, extra: &str| parse_spec(&format!("name = \"t\"\n[scope]\ntenant = \"{T}\"\n{scope}\n{extra}")).unwrap();
    let cfg = Config::default();
    let compile = |scope: &str, extra: &str| memhouse_core::policy::compile(&spec(scope, extra), &cfg, T, None).map_err(|v| format!("{v:?}"));
    assert!(compile("", HOLD).is_ok());
    for (extra, path) in [
        ("[types.semantic]\nhold_until_fulfilled = true", "types.semantic.hold_until_fulfilled"),
        ("[types.commitment]\ndefault_due_days = 3", "types.commitment.hold_until_fulfilled"),
        ("[types.commitment]\nhold_until_fulfilled = false\nmanual_fulfilment = true", "types.commitment.hold_until_fulfilled"),
        ("[types.commitment]\nhold_until_fulfilled = true\ndefault_due_days = 0", "types.commitment.default_due_days"),
        ("[recall]\norg_subjects = [\"customer:*\"]", "recall.org_subjects"),
        ("[recall]\norg_subjects = [\"a\", \"b\", \"c\", \"d\", \"e\"]", "recall.org_subjects"),
    ] {
        let e = compile("", extra).expect_err(extra);
        assert!(e.contains(path), "{extra}: {e}");
    }
    // A policy without either compiles to what it compiled to before these fields existed.
    let plain = serde_json::to_string(&memhouse_core::policy::default_policy(&cfg, T).policy).unwrap();
    assert!(!plain.contains("commitments") && !plain.contains("org_subjects"), "{plain}");
}

fn commit(id: uuid::Uuid) -> ReviewRequest {
    ReviewRequest { id, action: ReviewAction::Commit, reason: None, content: None }
}

/// The connector says that the thing was done; whether the promise was ours to make is still
/// the reviewer's to say (GOV-08).
#[tokio::test]
async fn a_connector_does_not_fulfil_what_no_reviewer_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(&format!("{HOLD}\n[write_gate]\nadmission = \"review\""))).await;
    let bot = agent(&e, "agent:support-bot", &["zendesk:*"], false).await;
    let desk = agent(&e, "agent:desk", &["zendesk:*"], true).await;
    let mut ids = vec![];
    for (text, due) in [("We will extend the trial by two weeks.", ahead(3)), ("We will waive the setup fee.", ahead(3)), ("We will refund the April invoice.", past(1))] {
        ids.push(bot.remember(promise(CUSTOMER, text, json!({ "ref": "zendesk:ticket:10", "due_at": due }))).await.unwrap().id);
    }
    let solved = report(ticket("10"), FULFILLED);
    let r = settle(&e, &desk, &solved, None).await.unwrap();
    assert_eq!((r.fulfilled, r.kept, r.changed()), (0, 3, 0));
    for id in &ids {
        let m = get(&e, *id).await;
        assert!(m.status == MemoryStatus::Candidate && commitment::waits_for_review(&m) && commitment::confirmation(&m).is_some(), "{:?}", m.metadata);
    }
    assert_eq!((audits(&e, "commitment.confirm").await.len(), audits(&e, "commitment.fulfil").await.len()), (3, 0));
    // The same report again changes nothing.
    assert_eq!(settle(&e, &desk, &solved, None).await.unwrap().kept, 0);
    let ask = || RecallRequest { tenant: Some(T.into()), subject: Some(CUSTOMER.into()), query: "trial fee refund".into(), ..Default::default() };
    assert!(e.recall(ask()).await.unwrap().hits.is_empty());

    // Expired unaccepted, it was never a promise: it is not recalled as an overdue one.
    assert_eq!(e.commitments_expire_due(T, chrono::Utc::now(), 10).await.unwrap(), 1);
    assert_eq!(commitment::state(&get(&e, ids[2]).await), Some(CommitmentState::Expired));
    assert!(e.recall(ask()).await.unwrap().hits.is_empty());

    // Accepted, it is fulfilled with what the connector said, by either way of accepting it.
    let dana = admin(&e);
    assert_eq!(dana.review(commit(ids[0])).await.unwrap().status, MemoryStatus::Committed);
    let m = get(&e, ids[0]).await;
    assert_eq!((commitment::state(&m), &m.metadata["commitment"]["fulfilled_by"]), (Some(CommitmentState::Fulfilled), &json!(ticket("10"))));
    let reworded = dana.review(ReviewRequest { content: Some("We will waive the setup fee for this customer in full.".into()), ..commit(ids[1]) }).await.unwrap();
    assert_eq!(reworded.status, MemoryStatus::Committed);
    assert_eq!(commitment::state(&get(&e, reworded.id).await), Some(CommitmentState::Fulfilled));

    // Open again before anyone accepted it: the confirmation no longer holds.
    let id = bot.remember(promise(CUSTOMER, "We will call the customer back.", json!({ "ref": "zendesk:ticket:11" }))).await.unwrap().id;
    assert_eq!(settle(&e, &desk, &report(ticket("11"), FULFILLED), None).await.unwrap().kept, 1);
    settle(&e, &desk, &report(ticket("11"), None), None).await.unwrap();
    assert!(commitment::confirmation(&get(&e, id).await).is_none());
    assert_eq!(dana.review(commit(id)).await.unwrap().status, MemoryStatus::Candidate);
}

/// A reviewer may accept a commitment between the moment a report or the retention pass read
/// it and the moment the change is written: what was planned on the proposal is not written
/// on the promise.
#[tokio::test]
async fn an_acceptance_in_between_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(&format!("{HOLD}\n[write_gate]\nadmission = \"review\""))).await;
    let bot = agent(&e, "agent:support-bot", &["zendesk:*"], false).await;
    let dana = admin(&e);

    // The connector read it as a proposal: accepted since, it is fulfilled, not only marked.
    let id = bot.remember(promise(CUSTOMER, "We will extend the trial.", json!({ "ref": "zendesk:ticket:20" }))).await.unwrap().id;
    let solved = report(ticket("20"), FULFILLED);
    let read = e.commitments_linked(T, &solved).await.unwrap();
    assert!(read.len() == 1 && commitment::waits_for_review(&read[0]));
    assert_eq!(dana.review(commit(id)).await.unwrap().status, MemoryStatus::Candidate);
    let r = dana.commitments_settle(&solved, read, None).await.unwrap();
    assert_eq!((r.fulfilled, r.kept, r.lost), (1, 0, 0));
    assert_eq!(commitment::state(&get(&e, id).await), Some(CommitmentState::Fulfilled));
    assert_eq!((audits(&e, "commitment.confirm").await.len(), audits(&e, "commitment.fulfil").await.len()), (0, 1));

    // Rejected since: nothing is left to settle, and that is no error.
    let id = bot.remember(promise(CUSTOMER, "We will waive the fee.", json!({ "ref": "zendesk:ticket:21" }))).await.unwrap().id;
    let solved = report(ticket("21"), FULFILLED);
    let read = e.commitments_linked(T, &solved).await.unwrap();
    dana.review(ReviewRequest { action: ReviewAction::Reject, ..commit(id) }).await.unwrap();
    assert_eq!(dana.commitments_settle(&solved, read, None).await.unwrap(), Default::default());

    // Reworded since: the record that took its place is the one that is fulfilled.
    let id = bot.remember(promise(CUSTOMER, "We will send a new cable.", json!({ "ref": "zendesk:ticket:22" }))).await.unwrap().id;
    let solved = report(ticket("22"), FULFILLED);
    let read = e.commitments_linked(T, &solved).await.unwrap();
    let new = dana.review(ReviewRequest { content: Some("We will send a new power cable by post.".into()), ..commit(id) }).await.unwrap().id;
    assert_eq!(dana.commitments_settle(&solved, read, None).await.unwrap().fulfilled, 1);
    assert_eq!(commitment::state(&get(&e, new).await), Some(CommitmentState::Fulfilled));

    // The retention pass read it as a proposal: the pass leaves it, the next one expires it as
    // the promise it is by then, and a recall lists it as overdue.
    let id = bot.remember(promise(CUSTOMER, "We will refund the invoice.", json!({ "due_at": past(1) }))).await.unwrap().id;
    let stale = commitment::expire(&get(&e, id).await, "system", "due", None, chrono::Utc::now());
    dana.review(commit(id)).await.unwrap();
    assert!(e.store.commitments_apply(T, &[stale], None).await.unwrap().is_empty());
    assert_eq!(e.commitments_expire_due(T, chrono::Utc::now(), 10).await.unwrap(), 1);
    assert!(get(&e, id).await.metadata["commitment"].get("unaccepted").is_none());
    let ask = RecallRequest { tenant: Some(T.into()), subject: Some(CUSTOMER.into()), query: "refund".into(), ..Default::default() };
    assert!(e.recall(ask).await.unwrap().hits.iter().any(|h| h.memory.id == id));
}

#[tokio::test]
async fn one_event_settles_every_commitment_that_names_its_object() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let mut p = promise(CUSTOMER, "We will do part 0 of the migration.", json!({ "ref": "zendesk:ticket:10" }));
    let first = e.remember(p.clone()).await.unwrap().id;
    let model = get(&e, first).await;
    p.wait = false;
    // More than one batch, written past the gate: what is tested is the reading.
    let rows: Vec<_> = (1..=commitment::SETTLE_BATCH)
        .map(|i| {
            let m = Memory { id: uuid::Uuid::now_v7(), content: format!("We will do part {i} of the migration."), ..model.clone() };
            memhouse_core::types::NewMemory::new(m, format!("part-{i}"))
        })
        .collect();
    e.store.insert(&rows).await.unwrap();
    let n = rows.len() as u64 + 1;
    assert_eq!(settle(&e, &admin(&e), &report(ticket("10"), FULFILLED), None).await.unwrap().fulfilled, n);
    assert!(e.commitments_linked(T, &report(ticket("10"), FULFILLED)).await.unwrap().is_empty());
    assert_eq!(settle(&e, &admin(&e), &report(ticket("10"), None), None).await.unwrap().reopened, n);
}

#[tokio::test]
async fn an_open_promise_is_recalled_whatever_else_the_subject_holds() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let text = "We will refund the March invoice.";
    let open = e.remember(promise(CUSTOMER, text, json!({ "due_at": ahead(5) }))).await.unwrap().id;
    let ask = || RecallRequest { tenant: Some(T.into()), subject: Some(CUSTOMER.into()), query: "March invoice refund".into(), k: Some(10), ..Default::default() };
    // The round it was made in says the same words: no confirmation, and no duplicate.
    let said = e.remember(RememberRequest { kind: Some(MemoryKind::Episodic), metadata: None, ..promise(CUSTOMER, text, json!({})) }).await.unwrap().id;
    let hits = e.recall(ask()).await.unwrap().hits;
    assert_eq!((hits[0].memory.id, hits[0].commitment), (open, Some(CommitmentState::Open)));
    assert!(hits.iter().any(|h| h.memory.id == said));

    // More commitments than one page holds, all due before it: long expired, and recent ones
    // under a label this reader is denied.
    let model = get(&e, open).await;
    let gone = |i: usize, days: i64, labels: &[&str]| {
        let mut m = Memory {
            id: uuid::Uuid::now_v7(),
            status: MemoryStatus::Expired,
            content: format!("We will send letter {i}."),
            labels: labels.iter().map(|l| l.to_string()).collect(),
            ..model.clone()
        };
        m.metadata["commitment"] = json!({ "held": true, "due_at": past(days), "expired_at": past(days), "expired_reason": "due" });
        memhouse_core::types::NewMemory::new(m, format!("letter-{i}"))
    };
    let rows: Vec<_> = (0..120).map(|i| gone(i, 90, &[])).chain((120..240).map(|i| gone(i, 2, &["legal"]))).collect();
    e.store.insert(&rows).await.unwrap();
    let mut p = agent(&e, "agent:support", &["zendesk:*"], true).await.who.principal.clone();
    p.denied_labels = vec!["legal".into()];
    e.store.principal_put(&p).await.unwrap();
    let reader = e.caller(Identity { scopes: PrincipalKind::Agent.permissions(), principal: p, user: None, key_id: None, expires_at: None, via: Via::Key });
    let hits = reader.recall(ask()).await.unwrap().hits;
    assert_eq!((hits[0].memory.id, hits[0].commitment), (open, Some(CommitmentState::Open)));
    assert!(hits.iter().all(|h| h.commitment != Some(CommitmentState::Expired)));
}

#[tokio::test]
async fn a_promise_about_a_changed_file_is_left_out_like_any_stale_memory() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let code_ref = |hash: &str| serde_json::from_value(json!({ "path": "src/a.rs", "blob_hash": hash })).unwrap();
    let r = e
        .remember(RememberRequest { code_refs: vec![code_ref("1111111111111111111111111111111111111111")], ..promise(CUSTOMER, "We will fix the parser.", json!({})) })
        .await
        .unwrap();
    let ask = |stale: bool| RecallRequest { tenant: Some(T.into()), subject: Some(CUSTOMER.into()), query: "parser".into(), include_stale: stale, ..Default::default() };
    assert_eq!(e.recall(ask(false)).await.unwrap().hits.len(), 1);
    let changed = serde_json::from_value(json!({ "subject": CUSTOMER, "files": [{ "path": "src/a.rs", "blob_hash": "2222222222222222222222222222222222222222" }] })).unwrap();
    admin(&e).files_changed(changed).await.unwrap();
    assert!(get(&e, r.id).await.stale_since.is_some());
    assert!(e.recall(ask(false)).await.unwrap().hits.is_empty());
    assert_eq!(e.recall(ask(true)).await.unwrap().hits.len(), 1);
}

#[tokio::test]
async fn a_rewording_keeps_the_hold_also_after_the_policy_dropped_it() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let r = e.remember(promise(CUSTOMER, "We will refund the March invoice.", json!({ "ref": "zendesk:ticket:10", "due_at": ahead(5) }))).await.unwrap();
    let due = commitment::due_at(&get(&e, r.id).await);
    activate(&e, "").await;
    // Now a commitment commits as it is written, and its text can't stand in for a held one.
    let plain = e.remember(promise(CUSTOMER, "We will pay the March invoice back.", json!({}))).await.unwrap();
    assert_eq!(plain.status, MemoryStatus::Committed);
    let dana = admin(&e);
    says(dana.review(ReviewRequest { content: Some("We will pay the March invoice back.".into()), ..commit(r.id) }).await, "not an open commitment");
    assert_eq!(commitment::state(&get(&e, r.id).await), Some(CommitmentState::Open));
    let out = dana.review(ReviewRequest { content: Some("We will refund the March invoice by bank transfer, in full.".into()), ..commit(r.id) }).await.unwrap();
    let m = get(&e, out.id).await;
    assert_eq!((out.status, commitment::state(&m), commitment::due_at(&m)), (MemoryStatus::Candidate, Some(CommitmentState::Open), due));
    assert_eq!(settle(&e, &dana, &report(ticket("10"), FULFILLED), None).await.unwrap().fulfilled, 1);
}

#[tokio::test]
async fn a_rewording_into_a_promise_that_waits_accepts_that_one() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(&format!("{HOLD}\n[write_gate]\nadmission = \"review\""))).await;
    let bot = agent(&e, "agent:support-bot", &["zendesk:*"], false).await;
    let due = ahead(3);
    let a = bot.remember(promise(CUSTOMER, "We will refund the March invoice.", json!({ "due_at": due }))).await.unwrap().id;
    let b = bot.remember(promise(CUSTOMER, "We will send a replacement router.", json!({ "due_at": due }))).await.unwrap().id;
    // Not into a promise about another object, or due at another time: what is confirmed of
    // the one would be said of the other. The same words are then a promise of their own.
    for (i, (text, c)) in
        [("We will call back on Friday.", json!({ "due_at": due, "ref": "zendesk:ticket:7" })), ("We will visit the site.", json!({ "due_at": ahead(9) }))].into_iter().enumerate()
    {
        let one = bot.remember(promise(CUSTOMER, &format!("We will do what was asked in letter {i}."), json!({ "due_at": due }))).await.unwrap().id;
        let other = bot.remember(promise(CUSTOMER, text, c)).await.unwrap().id;
        let out = admin(&e).review(ReviewRequest { content: Some(text.into()), ..commit(one) }).await.unwrap();
        let (new, other) = (get(&e, out.id).await, get(&e, other).await);
        assert!(new.id != other.id && !commitment::same_promise(&new, &other), "{:?} {:?}", new.metadata, other.metadata);
        assert_eq!((commitment::due_at(&new).map(commitment::stamp), commitment::reference(&new)), (Some(due.clone()), None));
        assert!(!commitment::waits_for_review(&new) && other.status == MemoryStatus::Candidate && commitment::waits_for_review(&other));
        assert_eq!(get(&e, one).await.status, MemoryStatus::Rejected);
    }
    let made = get(&e, a).await.created_at;
    assert!(made < get(&e, b).await.created_at);
    let out = admin(&e).review(ReviewRequest { content: Some("We will send a replacement router.".into()), ..commit(a) }).await.unwrap();
    assert_eq!((out.id, out.status), (b, MemoryStatus::Candidate));
    let kept = get(&e, b).await;
    assert!(!commitment::waits_for_review(&kept));
    assert!((commitment::promised_at(&kept) - made).num_milliseconds().abs() <= 1, "one promise, made when the first of the two was: {:?}", kept.metadata);
    assert_eq!(get(&e, a).await.status, MemoryStatus::Rejected);
}

#[tokio::test]
async fn phone_redaction_leaves_a_ticket_number_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(&format!("{HOLD}\n[redaction]\ncategories = [\"secret\", \"card\", \"ssn\", \"iban\", \"email\", \"phone\"]"))).await;
    for r in [json!("zendesk:ticket:4155550134"), json!({ "provider": "zendesk", "object": "ticket", "id": 4155550134u64 })] {
        let text = format!("We will call 415-555-0134 back about {}.", if r.is_string() { "the invoice" } else { "the router" });
        let mut p = promise(CUSTOMER, &text, json!({ "ref": r }));
        p.metadata.as_mut().unwrap()["note"] = json!("415-555-0134");
        let w = e.remember(p).await.unwrap();
        let m = stored(&e, &w).await;
        assert_eq!(commitment::reference(&m), Some(ticket("4155550134")));
        assert!(!m.content.contains("0134") && !m.metadata["note"].as_str().unwrap().contains("0134"), "{} {}", m.content, m.metadata);
    }
    // Another kind of number is no ticket's: redacted, and then it names nothing.
    says(e.remember(promise(CUSTOMER, "We will refund the card.", json!({ "ref": "zendesk:ticket:4111111111111111" }))).await, "metadata.commitment.ref");
}

/// Lets a caller read everything, and in the org subject only documents of one team.
struct NarrowOrg;

#[async_trait::async_trait]
impl memhouse_core::access::Authorizer for NarrowOrg {
    fn name(&self) -> &str {
        "narrow-org"
    }
    async fn authorize(&self, who: &Identity, req: &memhouse_core::access::AccessRequest) -> memhouse_core::access::Decision {
        let mut d = memhouse_core::access::ScopeAuthorizer::new(&Config::default()).authorize(who, req).await;
        if req.subject.as_deref() == Some("kb") {
            d.kinds = vec![MemoryKind::Document];
            d.scope.team = Some("support".into());
        }
        d
    }
}

#[tokio::test]
async fn the_org_partition_is_read_under_its_own_decision_and_grants() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some("[recall]\norg_subjects = [\"kb\"]")).await;
    let scoped = |scope: serde_json::Value| Some(serde_json::from_value(scope).unwrap());
    let put = |subject: &str, kind: MemoryKind, text: &str, scope: serde_json::Value| RememberRequest {
        kind: Some(kind),
        metadata: None,
        scope: scoped(scope),
        ..promise(subject, text, json!({}))
    };
    let ask = || RecallRequest { tenant: Some(T.into()), subject: Some("customer:1".into()), query: "reset the router".into(), k: Some(20), ..Default::default() };
    let org = |r: memhouse_core::types::RecallResult| r.hits.into_iter().filter(|h| h.org).map(|h| h.memory.id).collect::<Vec<_>>();

    // A grant given for the customer says nothing about the organisation's subject.
    let private = e.remember(put("kb", MemoryKind::Document, "Reset the router with the red button.", json!({ "agent": "agent:a" }))).await.unwrap().id;
    let theirs = e.remember(put("customer:1", MemoryKind::Semantic, "The router was reset by agent a.", json!({ "agent": "agent:a" }))).await.unwrap().id;
    agent(&e, "agent:a", &["customer:*", "kb"], true).await;
    let b = agent(&e, "agent:b", &["customer:*", "kb"], true).await;
    let grant = |subject: &str| serde_json::from_value(json!({ "grantor": "agent:a", "grantee": "agent:b", "subjects": subject })).unwrap();
    admin(&e).grant_create(&grant("customer:1")).await.unwrap();
    let seen = b.recall(ask()).await.unwrap();
    assert!(seen.hits.iter().any(|h| h.memory.id == theirs) && seen.hits.iter().all(|h| h.memory.id != private));
    admin(&e).grant_create(&grant("kb")).await.unwrap();
    assert_eq!(org(b.recall(ask()).await.unwrap()), [private]);

    // The decision about the org subject may be narrower than the one about the customer.
    let mut other = vec![];
    for (kind, text, scope) in [
        (MemoryKind::Document, "Router reset, for the sales team.", json!({ "team": "sales" })),
        (MemoryKind::Semantic, "Routers are reset every spring.", json!({ "team": "support" })),
    ] {
        other.push(e.remember(put("kb", kind, text, scope)).await.unwrap().id);
    }
    let theirs = e.remember(put("kb", MemoryKind::Document, "Router reset, for the support team.", json!({ "team": "support" }))).await.unwrap().id;
    let all = org(admin(&e).recall(ask()).await.unwrap());
    assert!(other.iter().all(|id| all.contains(id)), "the default decision reads them all");
    let e = e.with_authorizer(Arc::new(NarrowOrg));
    let got = org(admin(&e).recall(ask()).await.unwrap());
    assert!(got.contains(&theirs) && other.iter().all(|id| !got.contains(id)), "{got:?}");
    // No kind in common: nothing of it, not everything.
    assert!(org(admin(&e).recall(RecallRequest { kinds: Some(vec![MemoryKind::Semantic]), ..ask() }).await.unwrap()).is_empty());
}

/// A rewording moves the connector's confirmation and retires the record it was on in one
/// transaction: taken back in between, it is not carried over, and neither record changes.
#[tokio::test]
async fn a_rewording_and_a_reopened_ticket_do_not_cross() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(&format!("{HOLD}\n[write_gate]\nadmission = \"review\""))).await;
    let bot = agent(&e, "agent:support-bot", &["zendesk:*"], false).await;
    let desk = agent(&e, "agent:desk", &["zendesk:*"], true).await;
    let c = json!({ "ref": "zendesk:ticket:10", "due_at": ahead(3) });
    let old = bot.remember(promise(CUSTOMER, "We will extend the trial.", c.clone())).await.unwrap().id;
    settle(&e, &desk, &report(ticket("10"), FULFILLED), None).await.unwrap();
    let new = bot.remember(promise(CUSTOMER, "We will extend the trial by two weeks.", c)).await.unwrap().id;
    let changes = commitment::reword(&get(&e, old).await, &get(&e, new).await, "user:dana", json!({}));
    assert_eq!(changes.iter().map(|c| c.to).collect::<Vec<_>>(), [MemoryStatus::Committed, MemoryStatus::Rejected]);
    settle(&e, &desk, &report(ticket("10"), None), None).await.unwrap();
    assert!(e.store.commitments_apply(T, &changes, None).await.unwrap().is_empty());
    for id in [old, new] {
        let m = get(&e, id).await;
        assert!(m.status == MemoryStatus::Candidate && commitment::waits_for_review(&m) && commitment::confirmation(&m).is_none(), "{:?}", m.metadata);
    }
    assert!(audits(&e, "memory.rephrase").await.is_empty());
}

/// When a promise was made decides which account confirms it and what can have fulfilled it.
/// Another wording does not make it a new promise, and only a review says that it is one.
#[tokio::test]
async fn a_promise_keeps_its_date_in_other_words() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let dana = admin(&e);
    let old = e.remember(promise(CUSTOMER, "We will refund the March invoice.", json!({ "ref": "zendesk:ticket:10" }))).await.unwrap().id;
    let made = get(&e, old).await.created_at;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let added = chrono::Utc::now();
    let new = dana.review(ReviewRequest { content: Some("We will refund the March invoice in full, by bank transfer.".into()), ..commit(old) }).await.unwrap().id;
    let again = dana.review(ReviewRequest { content: Some("The March invoice is refunded in full by our finance team.".into()), ..commit(new) }).await.unwrap().id;
    let m = get(&e, again).await;
    assert!(m.created_at > added && (commitment::promised_at(&m) - made).num_milliseconds().abs() <= 1, "{:?}", m.metadata);
    let since = SettleRequest { since: Some(added), ..report(ticket("10"), FULFILLED) };
    assert_eq!(settle(&e, &dana, &since, None).await.unwrap(), Default::default());

    // A writer names no record that its own replaces, and no date.
    let mut forged = promise(CUSTOMER, "We will send a replacement router.", json!({ "ref": "zendesk:ticket:10", "promised_at": past(9) }));
    forged.metadata.as_mut().unwrap()["rephrased_from"] = json!(again);
    let id = e.remember(forged).await.unwrap().id;
    let m = get(&e, id).await;
    assert!(commitment::promised_at(&m) == m.created_at && m.metadata.get("rephrased_from").is_none(), "{:?}", m.metadata);
    assert_eq!(settle(&e, &dana, &since, None).await.unwrap().fulfilled, 1);
    assert_eq!(commitment::state(&get(&e, again).await), Some(CommitmentState::Open));
}

/// A page applied late, or twice, says that the ticket was solved: not that what was promised
/// about it since then was done. A deleted ticket ends every promise about it.
#[tokio::test]
async fn what_was_promised_after_the_ticket_was_solved_stays_open() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let id = e.remember(promise(CUSTOMER, "We will check that it still works next month.", json!({ "ref": "zendesk:ticket:10" }))).await.unwrap().id;
    let at = |outcome, seconds| report(ticket("10"), Some(Settlement { outcome, at: Some(chrono::Utc::now() - chrono::Duration::seconds(seconds)) }));
    assert_eq!(settle(&e, &admin(&e), &at(Outcome::Fulfilled, 60), None).await.unwrap().changed(), 0);
    assert_eq!(commitment::state(&get(&e, id).await), Some(CommitmentState::Open));
    assert_eq!(settle(&e, &admin(&e), &at(Outcome::Cancelled, 60), None).await.unwrap().cancelled, 1);
}

/// Reads of a customer are cut to one kind; the org subject is under no such limit.
struct NarrowCustomer;

#[async_trait::async_trait]
impl memhouse_core::access::Authorizer for NarrowCustomer {
    fn name(&self) -> &str {
        "narrow-customer"
    }
    async fn authorize(&self, who: &Identity, req: &memhouse_core::access::AccessRequest) -> memhouse_core::access::Decision {
        let mut d = memhouse_core::access::ScopeAuthorizer::new(&Config::default()).authorize(who, req).await;
        if req.subject.as_deref() == Some("customer:1") {
            d.kinds = vec![MemoryKind::Semantic];
        }
        d
    }
}

#[tokio::test]
async fn a_limit_on_the_customers_kinds_is_none_on_the_organisations() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some("[recall]\norg_subjects = [\"kb\"]")).await;
    let put = |kind, text: &str| RememberRequest { kind: Some(kind), metadata: None, ..promise("kb", text, json!({})) };
    let doc = e.remember(put(MemoryKind::Document, "Reset the router with the red button.")).await.unwrap().id;
    let fact = e.remember(put(MemoryKind::Semantic, "Routers are reset every spring.")).await.unwrap().id;
    let e = e.with_authorizer(Arc::new(NarrowCustomer));
    let ask = |kinds| RecallRequest { tenant: Some(T.into()), subject: Some("customer:1".into()), query: "reset the router".into(), k: Some(20), kinds, ..Default::default() };
    let org = |r: memhouse_core::types::RecallResult| r.hits.into_iter().filter(|h| h.org).map(|h| h.memory.id).collect::<Vec<_>>();
    let all = org(admin(&e).recall(ask(None)).await.unwrap());
    assert!(all.contains(&doc) && all.contains(&fact), "{all:?}");
    assert_eq!(org(admin(&e).recall(ask(Some(vec![MemoryKind::Semantic]))).await.unwrap()), [fact]);
    // An empty list asks for no kind: not for every kind the organisation has.
    assert_eq!(admin(&e).recall(ask(Some(vec![]))).await.unwrap().hits.len(), 0);
}

/// The same sentence about another ticket, or due at another time, is another promise, with
/// and without the hold; the same one given again is not.
#[tokio::test]
async fn the_same_words_about_another_ticket_are_another_promise() {
    for hold in [Some(HOLD), None] {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path(), hold).await;
        let text = "We will refund the difference.";
        let (soon, late) = (ahead(3), ahead(9));
        let mut ids = vec![];
        for c in
            [json!({ "ref": "zendesk:ticket:10", "due_at": soon }), json!({ "ref": "zendesk:ticket:11", "due_at": soon }), json!({ "ref": "zendesk:ticket:10", "due_at": late })]
        {
            let first = e.remember(promise(CUSTOMER, text, c.clone())).await.unwrap();
            assert!(!first.deduplicated && !ids.contains(&first.id), "{hold:?} {c}: {:?}", first.note);
            let m = get(&e, first.id).await;
            assert_eq!(
                (commitment::reference(&m).map(|r| r.id), commitment::due_at(&m).map(commitment::stamp)),
                (c["ref"].as_str().map(|r| r[15..].to_string()), c["due_at"].as_str().map(String::from))
            );
            let again = e.remember(promise(CUSTOMER, text, c)).await.unwrap();
            assert_eq!((again.id, again.deduplicated), (first.id, true));
            ids.push(first.id);
        }
        // The reference as an object is the reference as a text.
        let same = json!({ "ref": { "provider": "zendesk", "object": "ticket", "id": 11 }, "due_at": soon });
        assert_eq!(e.remember(promise(CUSTOMER, text, same)).await.unwrap().id, ids[1]);
    }
    // One solved ticket confirms its own promises only. Under the hold `valid_to` is a due date.
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let mut ids = vec![];
    for t in ["10", "11"] {
        ids.push(e.remember(promise(CUSTOMER, "We will call back.", json!({ "ref": format!("zendesk:ticket:{t}") }))).await.unwrap().id);
    }
    assert_eq!(settle(&e, &admin(&e), &report(ticket("10"), FULFILLED), None).await.unwrap().fulfilled, 1);
    assert_eq!([commitment::state(&get(&e, ids[0]).await), commitment::state(&get(&e, ids[1]).await)], [Some(CommitmentState::Fulfilled), Some(CommitmentState::Open)]);
    let until = |days: i64| RememberRequest { valid_to: Some(chrono::Utc::now() + chrono::Duration::days(days)), ..promise(CUSTOMER, "We will visit the site.", json!({})) };
    assert_ne!(e.remember(until(2)).await.unwrap().id, e.remember(until(4)).await.unwrap().id);
}

/// A rewording that is open already, promised later than the record it replaces, keeps the
/// time of the first promise, audited.
#[tokio::test]
async fn a_rewording_into_an_open_promise_keeps_the_earlier_date() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let c = json!({ "ref": "zendesk:ticket:10", "due_at": ahead(3) });
    let old = e.remember(promise(CUSTOMER, "We will refund the invoice.", c.clone())).await.unwrap().id;
    let new = e.remember(promise(CUSTOMER, "The March invoice is paid back in full by us.", c)).await.unwrap().id;
    // No provider of that name: which account the two mean cannot be told.
    let review = || ReviewRequest { content: Some("The March invoice is paid back in full by us.".into()), ..commit(old) };
    says(admin(&e).review(review()).await, "another account");
    let (a, b) = (get(&e, old).await, get(&e, new).await);
    let changes = commitment::reword(&a, &b, "user:dana", json!({ "replaced_by": new }));
    assert_eq!(changes.len(), 2);
    assert_eq!(e.store.commitments_apply(T, &changes, None).await.unwrap().len(), 2);
    let kept = get(&e, new).await;
    assert_eq!((commitment::state(&kept), get(&e, old).await.status), (Some(CommitmentState::Open), MemoryStatus::Rejected));
    assert!((commitment::promised_at(&kept) - a.created_at).num_milliseconds().abs() <= 1, "{:?}", kept.metadata);
    let merged = audits(&e, "commitment.reword").await;
    assert_eq!((merged.len(), merged[0].memory_id, merged[0].detail["replaces"].clone()), (1, Some(new), json!(old)));
}

/// The labels a review was made for are those the store finds when it writes, on both records:
/// also on an open promise that the review changes nothing of, and when it takes a wording back.
#[tokio::test]
async fn a_relabelled_wording_is_neither_taken_nor_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let c = json!({ "ref": "zendesk:ticket:10", "due_at": ahead(3) });
    // The survivor was promised first: neither its state nor its time would change.
    let new = e.remember(promise(CUSTOMER, "The March invoice is paid back in full by us.", c.clone())).await.unwrap().id;
    let old = e.remember(promise(CUSTOMER, "We will refund the invoice.", c)).await.unwrap().id;
    let (a, b) = (get(&e, old).await, get(&e, new).await);
    let changes = commitment::reword(&a, &b, "user:dana", json!({ "replaced_by": new }));
    let back = commitment::withdraw(&b, "user:dana", "not taken");
    e.store.set_labels(T, new, &["legal".into()]).await.unwrap();
    assert!(e.store.commitments_apply(T, &changes, None).await.unwrap().is_empty());
    assert!(e.store.commitments_apply(T, &[back], None).await.unwrap().is_empty());
    for id in [old, new] {
        assert_eq!(commitment::state(&get(&e, id).await), Some(CommitmentState::Open));
    }
}

/// Between the write of a new wording and the end of its review both records are open. The
/// ticket solved then settles the reviewed one alone, so that the review, refused, can take
/// its wording back; once the reviewed one is rejected, the wording is what it settles.
#[tokio::test]
async fn a_ticket_solved_in_the_middle_of_a_rewording_settles_one_record() {
    for refused in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path(), Some(HOLD)).await;
        let c = json!({ "ref": "zendesk:ticket:10", "due_at": ahead(3) });
        let old = e.remember(promise(CUSTOMER, "We will refund the invoice.", c.clone())).await.unwrap().id;
        let new = e.remember(promise(CUSTOMER, "The March invoice is paid back in full by us.", c)).await.unwrap().id;
        // As the review writes it: no writer can say this of its own record.
        let raw = rusqlite::Connection::open(dir.path().join("memhouse.db")).unwrap();
        raw.execute("UPDATE mh_memory SET metadata = json_set(metadata, '$.rephrased_from', ?1) WHERE id = ?2", [old.to_string(), new.to_string()]).unwrap();
        drop(raw);
        let (a, b) = (get(&e, old).await, get(&e, new).await);
        let changes = commitment::reword(&a, &b, "user:dana", json!({ "replaced_by": new }));
        let solved = report(ticket("10"), FULFILLED);
        // What the settlement read before the rewording is done.
        let found = e.commitments_linked(T, &solved).await.unwrap();
        assert_eq!(found.iter().map(|m| m.id).collect::<Vec<_>>(), [old]);
        let dana = admin(&e);
        if refused {
            assert_eq!(dana.commitments_settle(&solved, found, None).await.unwrap().fulfilled, 1);
            assert!(e.store.commitments_apply(T, &changes, None).await.unwrap().is_empty());
            assert_eq!(dana.review(ReviewRequest { id: new, action: ReviewAction::Reject, reason: None, content: None }).await.unwrap().status, MemoryStatus::Rejected);
            assert_eq!(commitment::state(&get(&e, old).await), Some(CommitmentState::Fulfilled));
        } else {
            assert_eq!(e.store.commitments_apply(T, &changes, None).await.unwrap().len(), changes.len());
            assert_eq!(dana.commitments_settle(&solved, found, None).await.unwrap().fulfilled, 1);
            assert_eq!(get(&e, old).await.status, MemoryStatus::Rejected);
            assert_eq!(commitment::state(&get(&e, new).await), Some(CommitmentState::Fulfilled));
        }
    }
}

/// Lets a caller revise, and hides what carries a label only from the decision's own limits.
struct HidesBilling;

#[async_trait::async_trait]
impl memhouse_core::access::Authorizer for HidesBilling {
    fn name(&self) -> &str {
        "hides-billing"
    }
    async fn authorize(&self, who: &Identity, req: &memhouse_core::access::AccessRequest) -> memhouse_core::access::Decision {
        let mut d = memhouse_core::access::ScopeAuthorizer::new(&Config::default()).authorize(who, req).await;
        d.denied_labels = vec!["billing".into()];
        d
    }
}

#[tokio::test]
async fn a_settlement_hidden_from_the_settler_is_audited_as_denied() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let id =
        e.remember(RememberRequest { labels: vec!["billing".into()], ..promise(CUSTOMER, "We will refund the invoice.", json!({ "ref": "zendesk:ticket:10" })) }).await.unwrap().id;
    let e = e.with_authorizer(Arc::new(HidesBilling));
    let r = settle(&e, &admin(&e), &report(ticket("10"), FULFILLED), None).await.unwrap();
    assert_eq!((r.fulfilled, r.refused), (0, 1));
    assert_eq!(commitment::state(&get(&e, id).await), Some(CommitmentState::Open));
    let denied = audits(&e, "access.denied").await;
    assert_eq!((denied.len(), denied[0].detail["rule"].as_str(), denied[0].subject.as_deref()), (1, Some("visibility"), Some(CUSTOMER)));
}

/// The last digits of this id pass for a card number. Metadata points at records by id, so
/// redacting one would cut the link (GOV-05); a card number beside it is redacted as ever.
#[tokio::test]
async fn an_id_of_a_record_in_metadata_is_not_taken_for_a_card_number() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), None).await;
    let id = "01a29cc2-04b8-73c1-8293-989773815223";
    let r = e
        .remember(RememberRequest {
            metadata: Some(json!({ "see": id, "all": [id], "note": format!("{id} 4111 1111 1111 1111") })),
            ..promise(CUSTOMER, "We will call back.", json!({ "ref": "zendesk:ticket:11" }))
        })
        .await
        .unwrap();
    assert_eq!(r.redactions, ["card"]);
    let m = stored(&e, &r).await.metadata;
    assert_eq!((m["see"].as_str(), m["all"][0].as_str()), (Some(id), Some(id)));
    assert!(!m["note"].as_str().unwrap().contains("4111"), "{m}");
}

/// Marks `id` as a review's new wording for `old`, as `rephrase` writes it: no writer can.
fn as_wording_of(dir: &std::path::Path, id: uuid::Uuid, old: uuid::Uuid) {
    let raw = rusqlite::Connection::open(dir.join("memhouse.db")).unwrap();
    raw.execute("UPDATE mh_memory SET metadata = json_set(metadata, '$.rephrased_from', ?1) WHERE id = ?2", [old.to_string(), id.to_string()]).unwrap();
}

/// Two reviews reword one promise at once: one wins, and the other is cut off before it takes
/// its wording back. The reviewed record is rejected, and that makes only the winner's wording
/// the promise. The other one is a promise once a reviewer accepts it.
#[tokio::test]
async fn only_the_wording_a_review_put_in_use_is_settled() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let c = json!({ "ref": "zendesk:ticket:10", "due_at": ahead(3) });
    let write = async |text: &str| e.remember(promise(CUSTOMER, text, c.clone())).await.unwrap().id;
    let old = write("We will refund the invoice.").await;
    let taken = write("The March invoice is paid back in full by us.").await;
    let left = write("Our accounting team transfers the money for March again.").await;
    as_wording_of(dir.path(), taken, old);
    as_wording_of(dir.path(), left, old);
    let changes = commitment::reword(&get(&e, old).await, &get(&e, taken).await, "user:dana", json!({ "replaced_by": taken }));
    assert_eq!(e.store.commitments_apply(T, &changes, None).await.unwrap().len(), 2);
    let solved = report(ticket("10"), FULFILLED);
    let dana = admin(&e);
    assert_eq!(settle(&e, &dana, &solved, None).await.unwrap(), commitment::SettleReport { fulfilled: 1, ..Default::default() });
    assert_eq!(commitment::state(&get(&e, taken).await), Some(CommitmentState::Fulfilled));
    assert_eq!(commitment::state(&get(&e, left).await), Some(CommitmentState::Open));
    // Accepted on its own, it is one more promise about the ticket.
    let accepted = dana.review(ReviewRequest { id: left, action: ReviewAction::Commit, reason: None, content: None }).await.unwrap();
    assert_eq!((accepted.status, audits(&e, "commitment.accept").await.len()), (MemoryStatus::Candidate, 1));
    assert_eq!(settle(&e, &dana, &solved, None).await.unwrap().fulfilled, 1);
}

/// A reviewed record rejected on its own leaves nothing to settle, though a wording of it is
/// still stored. No write or revision can say of itself that it is in use, or a wording.
#[tokio::test]
async fn a_wording_left_behind_is_not_settled_because_its_original_was_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let c = json!({ "ref": "zendesk:ticket:10", "adopted_at": past(1) });
    let old = e.remember(promise(CUSTOMER, "We will refund the invoice.", c.clone())).await.unwrap().id;
    let left = e.remember(promise(CUSTOMER, "The March invoice is paid back in full by us.", c)).await.unwrap().id;
    as_wording_of(dir.path(), left, old);
    assert!(commitment::is_unadopted(&get(&e, left).await));
    let dana = admin(&e);
    dana.review(ReviewRequest { id: old, action: ReviewAction::Reject, reason: None, content: None }).await.unwrap();
    assert_eq!(settle(&e, &dana, &report(ticket("10"), FULFILLED), None).await.unwrap().changed(), 0);
    assert_eq!(commitment::state(&get(&e, left).await), Some(CommitmentState::Open));
    // Nor is it recalled as a promise, open or overdue: nobody decided that it is one.
    let ask =
        |include_candidates| RecallRequest { tenant: Some(T.into()), subject: Some(CUSTOMER.into()), query: "March invoice".into(), include_candidates, ..Default::default() };
    let lists = async |include_candidates| e.recall(ask(include_candidates)).await.unwrap().hits.iter().any(|h| h.memory.id == left);
    assert!(!lists(false).await && lists(true).await);
    let later = chrono::Utc::now() + chrono::Duration::days(30);
    assert_eq!(e.commitments_expire_due(T, later, 10).await.unwrap(), 1);
    assert_eq!(get(&e, left).await.metadata["commitment"]["unaccepted"], json!(true));
    assert!(!lists(false).await);
}

/// Once the policy holds no commitments, a fulfilled one can be revised. Its revision is a
/// commitment like any other of that policy, also when the record it revises was a review's
/// wording: it is no wording itself, held where nothing would settle it.
#[tokio::test]
async fn a_revision_of_a_reworded_promise_is_no_wording() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let old = e.remember(promise(CUSTOMER, "We will refund the invoice.", json!({ "ref": "zendesk:ticket:10" }))).await.unwrap().id;
    let dana = admin(&e);
    let content = Some("The March invoice is paid back in full by us.".to_string());
    let new = dana.review(ReviewRequest { id: old, action: ReviewAction::Commit, reason: None, content }).await.unwrap().id;
    let solved = report(ticket("10"), FULFILLED);
    assert_eq!(settle(&e, &dana, &solved, None).await.unwrap().fulfilled, 1);
    activate(&e, "").await;
    let r = e.revise(ReviseRequest { id: new, content: "The April invoice is paid back in full by us.".into(), wait: true, ..Default::default() }).await.unwrap();
    let revised = get(&e, r.id).await;
    assert!(revised.status == MemoryStatus::Committed && !commitment::is_held(&revised) && revised.metadata.get("rephrased_from").is_none(), "{:?}", revised.metadata);
}

/// A promise that was accepted and is still in the intake queue when its ticket is solved is
/// stored first and settled: the sync does not come back for it.
#[tokio::test]
async fn a_promise_still_in_intake_is_settled() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let write = |subject: &str, n: &str| {
        e.remember(RememberRequest { wait: false, ..promise(subject, &format!("We will refund invoice {n}."), json!({ "ref": format!("zendesk:ticket:{n}") })) })
    };
    let (named, other) = (write(CUSTOMER, "10").await.unwrap().id, write("customer:2", "11").await.unwrap().id);
    assert!(e.store.get(T, named).await.unwrap().is_none(), "queued, not stored");
    // An agent whose writes are proposals settles nothing, though it may revise the record. It
    // is refused before anything is waited for, and again once the record is stored.
    let solved = report(ticket("10"), FULFILLED);
    let proposer = agent(&e, "agent:proposer", &[CUSTOMER], false).await;
    let refused = settle(&e, &proposer, &solved, None).await.unwrap();
    assert_eq!((refused.changed(), refused.refused), (0, 0));
    let denied = async || audits(&e, "access.denied").await.iter().filter(|a| a.actor == "agent:proposer" && a.detail["rule"] == "propose_only").count();
    assert_eq!(denied().await, 1);
    // Nor is a promise made after the ticket was solved waited for: it is another one.
    let earlier = report(ticket("10"), Some(Settlement { outcome: Outcome::Fulfilled, at: Some(chrono::Utc::now() - chrono::Duration::hours(1)) }));
    assert!(admin(&e).commitments_linked(&earlier).await.unwrap().is_empty());
    assert_eq!(settle(&e, &admin(&e), &solved, None).await.unwrap().fulfilled, 1);
    assert_eq!(commitment::state(&get(&e, named).await), Some(CommitmentState::Fulfilled));
    assert_eq!(denied().await, 1);
    // The other ticket's promise was not waited for, and is as it was.
    assert!(e.settle_subject(Some(T.into()), "customer:2", std::time::Duration::from_secs(5)).await.unwrap());
    assert_eq!(commitment::state(&get(&e, other).await), Some(CommitmentState::Open));
}

/// Disables the settling principal when it is asked about the first record of the second batch.
struct DisablesItself(std::sync::atomic::AtomicUsize, Arc<dyn Store>);

#[async_trait::async_trait]
impl memhouse_core::access::Authorizer for DisablesItself {
    fn name(&self) -> &str {
        "disables-itself"
    }
    async fn authorize(&self, who: &Identity, req: &memhouse_core::access::AccessRequest) -> memhouse_core::access::Decision {
        if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == commitment::SETTLE_BATCH {
            let mut p = who.principal.clone();
            p.disabled_at = Some(chrono::Utc::now());
            self.1.principal_put(&p).await.unwrap();
        }
        memhouse_core::access::ScopeAuthorizer::new(&Config::default()).authorize(who, req).await
    }
}

#[tokio::test]
async fn a_principal_disabled_in_the_middle_of_an_event_settles_no_further_batch() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path(), Some(HOLD)).await;
    let first = e.remember(promise(CUSTOMER, "We will do part 0 of the migration.", json!({ "ref": "zendesk:ticket:10" }))).await.unwrap().id;
    let model = get(&e, first).await;
    let rows: Vec<_> = (1..=commitment::SETTLE_BATCH)
        .map(|i| {
            let m = Memory { id: uuid::Uuid::now_v7(), content: format!("We will do part {i} of the migration."), ..model.clone() };
            memhouse_core::types::NewMemory::new(m, format!("part-{i}"))
        })
        .collect();
    e.store.insert(&rows).await.unwrap();
    let e = e.clone().with_authorizer(Arc::new(DisablesItself(Default::default(), e.store.clone())));
    let connector = agent(&e, "agent:connector", &[CUSTOMER], true).await;
    let solved = report(ticket("10"), FULFILLED);
    let linked = e.commitments_linked(T, &solved).await.unwrap();
    let mut done = commitment::SettleReport::default();
    says(connector.commitments_settle_into(&solved, linked, None, &mut done).await, "disabled");
    assert_eq!(done.fulfilled, commitment::SETTLE_BATCH as u64, "what was written before the refusal is counted");
    let left = e.commitments_linked(T, &report(ticket("10"), FULFILLED)).await.unwrap();
    assert_eq!((left.len(), audits(&e, "commitment.fulfil").await.len()), (1, commitment::SETTLE_BATCH));
}

// SPDX-License-Identifier: Apache-2.0
//! Access by relationship (G27), on a scratch database with two engines over it, as two processes
//! of one service:
//!
//! - `relationship_access`: with `access.authorizer = "rebac"` an agent or a user reads and writes a
//!   subject only through a relationship that gives it, for its purpose, and an agent no more than
//!   the user it acts for (ACC-01, ACC-09, SCALE-04, TR-AZ-04);
//! - `relationship_revocation`: a relationship ended in one process stops counting in the other
//!   within 5 seconds, and an uncached decision takes 5 ms or less at p95 (ACC-03, GOV-14,
//!   TR-AZ-02, TR-GW-04);
//! - `subject_links`: a link between two subjects gives no access and shows itself only to those who
//!   may read both (ACC-06).

use crate::governance::{check, errored, stub_engine, Check, Scratch};
use memhouse_core::access::{AccessRequest, Operation};
use memhouse_core::caller::Caller;
use memhouse_core::config::AuthorizerKind;
use memhouse_core::error::{code_of, ErrorCode};
use memhouse_core::identity::{Identity, Principal, PrincipalKind, Via};
use memhouse_core::links::LinkRequest;
use memhouse_core::relations::{RelationshipFilter, RelationshipRequest, Right};
use memhouse_core::types::*;
use memhouse_core::Engine;
use serde_json::json;
use std::time::{Duration, Instant};
use uuid::Uuid;

const TENANT: &str = "default";
/// ACC-03.
const LIMIT: Duration = Duration::from_secs(5);
/// TR-AZ-02.
const UNCACHED_MS: f64 = 5.0;

type Outcome = anyhow::Result<(bool, String, String)>;

pub(crate) async fn run(base: &Engine) -> Vec<Check> {
    let titles = [
        (
            "relationship_access",
            "ACC-01 / ACC-09 / SCALE-04 / TR-AZ-04 (G27)",
            "With access by relationship, a subject is read and written only through a relationship that gives it, and by an agent no further than by the user it acts for",
            "all",
        ),
        (
            "relationship_revocation",
            "ACC-03 / GOV-14 / TR-AZ-02 (G27)",
            "An ended relationship stops counting in every process within 5 s (p99); a decision that is not cached takes 5 ms or less (p95)",
            "≤ 5 s, ≤ 5 ms",
        ),
        ("subject_links", "ACC-06 (G27)", "A link between subjects gives no access, and is shown, made and removed only by those who may read or write both ends", "all"),
    ];
    let results = match scenarios(base).await {
        Ok(r) => r,
        Err(e) => titles.iter().map(|_| Err(anyhow::anyhow!("{e:#}"))).collect(),
    };
    titles
        .iter()
        .zip(results)
        .map(|((id, req, title, target), r)| match r {
            Ok((passed, value, detail)) => check(id, req, title, passed, value, target, detail),
            Err(e) => errored(id, req, title, target, e),
        })
        .collect()
}

async fn scenarios(base: &Engine) -> anyhow::Result<Vec<Outcome>> {
    let scratch = Scratch::create(base, "rebac").await?;
    let out = async {
        let node = |e: Engine| {
            let mut cfg = (*e.cfg).clone();
            cfg.access.authorizer = AuthorizerKind::Rebac;
            cfg.access.relationships.relations.0 = [("treats".to_string(), Right::Write), ("reviews".to_string(), Right::Read)].into();
            cfg.access.relationships.subjects = vec!["patient:*".into()];
            e.reconfigure(cfg)
        };
        let a = node(stub_engine(base, &scratch.url, "stub:t", 64, "", true).await?);
        let b = node(stub_engine(base, &scratch.url, "stub:t", 64, "", false).await?);
        Ok::<_, anyhow::Error>(vec![access(&a).await, revocation(&a, &b).await, links(&a).await])
    }
    .await;
    scratch.drop().await?;
    out
}

fn admin(e: &Engine) -> Caller {
    e.caller(Identity::operator(&e.cfg, "bench"))
}

async fn who(e: &Engine, kind: PrincipalKind, id: &str, user: Option<&str>) -> anyhow::Result<Caller> {
    let p = Principal::new(id, TENANT, kind, "bench");
    e.store.principal_put(&p).await?;
    Ok(e.caller(Identity { scopes: kind.permissions(), principal: p, user: user.map(String::from), key_id: None, expires_at: None, via: Via::Key }))
}

fn link(source: &str, relation: &str, object: &str) -> RelationshipRequest {
    RelationshipRequest { source: source.into(), relation: relation.into(), object: object.into(), ..Default::default() }
}

fn code<T>(r: &anyhow::Result<T>) -> Option<ErrorCode> {
    r.as_ref().err().map(code_of)
}

/// What a caller gets of one record and its subject: recall, read by id, list, write, revise.
async fn reach(c: &Caller, subject: &str, id: Uuid) -> [bool; 5] {
    let recall = c.recall(RecallRequest { subject: Some(subject.into()), query: "Chartmarker allergy".into(), k: Some(20), ..Default::default() }).await;
    let listed = c.list(subject.to_string(), None, false, 100, None).await;
    let text = format!("Chartmarker note {}", Uuid::new_v4().simple());
    let write = c.remember(RememberRequest { subject: Some(subject.into()), content: text.clone(), wait: true, ..Default::default() }).await;
    // The same text again: the record stays as it is, and the decision is what is asked for.
    let revise = c.revise(ReviseRequest { id, content: format!("Chartmarker allergy to penicillin, confirmed {text}"), wait: true, ..Default::default() }).await;
    [
        recall.is_ok_and(|r| r.hits.iter().any(|h| h.memory.content.contains("allergy"))),
        c.get(id).await.is_ok(),
        listed.is_ok_and(|p| !p.items.is_empty()),
        write.is_ok(),
        revise.is_ok(),
    ]
}

async fn access(e: &Engine) -> Outcome {
    let root = admin(e);
    let mut cases = 0;
    let mut wrong: Vec<String> = vec![];
    let mut case = |name: &str, ok: bool, got: String| {
        cases += 1;
        if !ok {
            wrong.push(format!("{name}: {got}"));
        }
    };
    let (none, read, all) = ([false; 5], [true, true, true, false, false], [true; 5]);
    let note =
        |subject: &str| RememberRequest { subject: Some(subject.into()), content: format!("Chartmarker allergy to penicillin of {subject}"), wait: true, ..Default::default() };
    // A record for each probe, since a probe that may write revises it.
    let mut ids = vec![];
    for n in 0..8 {
        ids.push(root.remember(note(&format!("patient:{n}"))).await?.id);
    }
    let ana = who(e, PrincipalKind::User, "user:ana", Some("user:ana")).await?;
    let bot = who(e, PrincipalKind::Agent, "agent:bot", Some("user:ana")).await?;
    let lone = who(e, PrincipalKind::Agent, "agent:lone", None).await?;

    for (name, c) in [("a user", &ana), ("an agent for a user", &bot), ("an agent alone", &lone)] {
        let got = reach(c, "patient:0", ids[0]).await;
        case(&format!("{name} without a relationship"), got == none, format!("{got:?}"));
    }
    let hidden = (code(&ana.get(ids[0]).await), code(&ana.get(Uuid::now_v7()).await));
    case("a record is not confirmed to exist", hidden == (Some(ErrorCode::NotFound), Some(ErrorCode::NotFound)), format!("{hidden:?}"));

    root.relationship_create(&link("user:ana", "knows", "patient:1")).await?;
    let got = reach(&ana, "patient:1", ids[1]).await;
    case("a relation the configuration doesn't name", got == none, format!("{got:?}"));
    root.relationship_create(&link("user:ana", "reviews", "patient:1")).await?;
    let got = reach(&ana, "patient:1", ids[1]).await;
    case("a relation that gives reading", got == read, format!("{got:?}"));

    // Through a team and a ward, for the user and for the agent that acts for it.
    let chain = [
        root.relationship_create(&link("user:ana", "member", "team:red")).await?.id,
        root.relationship_create(&link("team:red", "member", "ward:3")).await?.id,
        root.relationship_create(&link("ward:3", "treats", "patient:2")).await?.id,
    ];
    let got = reach(&ana, "patient:2", ids[2]).await;
    case("through a team and a ward", got == all, format!("{got:?}"));
    root.relationship_create(&link("ward:3", "treats", "patient:3")).await?;
    let got = reach(&bot, "patient:3", ids[3]).await;
    case("an agent for that user", got == all, format!("{got:?}"));
    let got = reach(&lone, "patient:3", ids[3]).await;
    case("an agent alone gets nothing of it", got == none, format!("{got:?}"));
    // An agent's own relationship doesn't widen what its user has.
    root.relationship_create(&link("agent:bot", "treats", "patient:4")).await?;
    let got = reach(&bot, "patient:4", ids[4]).await;
    case("an agent's own relationship, acting for a user without one", got == none, format!("{got:?}"));

    // GOV-04, TR-AZ-04: the explanation names the chain.
    let recalled = ana.recall(RecallRequest { subject: Some("patient:2".into()), query: "Chartmarker allergy".into(), ..Default::default() }).await?;
    let recall_id = recalled.recall_id.unwrap_or_default();
    let mut explained = ana.explain(recall_id).await;
    for _ in 0..50 {
        if explained.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        explained = ana.explain(recall_id).await;
    }
    let named = explained.as_ref().is_ok_and(|x| x.recall.relationships == chain && x.recall.authorizer == "rebac");
    case("the explanation names the chain", named, format!("{:?}", explained.map(|x| x.recall.relationships)));

    // A purpose, and the consent it rests on.
    root.relationship_create(&RelationshipRequest { purpose: Some("referral".into()), consent: Some("consent:5".into()), ..link("user:ana", "treats", "patient:5") }).await?;
    let got = reach(&ana, "patient:5", ids[5]).await;
    case("a relationship for a purpose, without one stated", got == none, format!("{got:?}"));
    let mut referred = who(e, PrincipalKind::User, "user:ana", Some("user:ana")).await?;
    referred.purpose = Some("referral".into());
    let got = reach(&referred, "patient:5", ids[5]).await;
    case("the purpose stated", got == all, format!("{got:?}"));
    root.relationship_end(&RelationshipFilter { consent: Some("consent:5".into()), ..Default::default() }).await?;
    let got = reach(&referred, "patient:5", ids[5]).await;
    case("the consent withdrawn", got == none, format!("{got:?}"));

    // A member leaves: nothing of the ward is left, nor of what was recalled before.
    root.relationship_end(&RelationshipFilter { id: Some(chain[0]), ..Default::default() }).await?;
    let got = reach(&ana, "patient:2", ids[2]).await;
    case("the membership ended", got == none, format!("{got:?}"));
    let after = ana.explain(recall_id).await;
    case("what was recalled before is not explained any more", code(&after) == Some(ErrorCode::NotFound), format!("{:?}", code(&after)));

    // Not every subject is decided by relationships, and not every operation.
    let handbook = root.remember(note("handbook:1")).await?.id;
    let got = reach(&ana, "handbook:1", handbook).await;
    case("a subject that needs no relationship", got == all, format!("{got:?}"));
    let got = reach(&root, "patient:6", ids[6]).await;
    case("an administrator", got == all, format!("{got:?}"));
    let wide = ana.forget(ForgetRequest { user: Some("user:ana".into()), ..Default::default() }).await;
    case("forgetting across subjects", code(&wide) == Some(ErrorCode::Forbidden), format!("{:?}", code(&wide)));
    // TR-AZ-03, PR-5: what can't be decided is refused as such.
    referred.relationships_at = u64::MAX >> 1;
    let unknown = referred.recall(RecallRequest { subject: Some("patient:1".into()), query: "Chartmarker".into(), ..Default::default() }).await;
    case("a change that is not known", code(&unknown) == Some(ErrorCode::Unavailable), format!("{:?}", code(&unknown)));
    Ok((wrong.is_empty(), format!("{}/{cases} cases", cases - wrong.len()), if wrong.is_empty() { "as the relationships say".into() } else { wrong.join("; ") }))
}

async fn links(e: &Engine) -> Outcome {
    let root = admin(e);
    let mut cases = 0;
    let mut wrong: Vec<String> = vec![];
    let mut case = |name: &str, ok: bool, got: String| {
        cases += 1;
        if !ok {
            wrong.push(format!("{name}: {got}"));
        }
    };
    let (mother, child, other) = ("patient:mother", "patient:child", "patient:other");
    let to = |subject: &str, linked: &str, memory_id: Option<Uuid>| LinkRequest { subject: subject.into(), linked_subject: linked.into(), link_type: "newborn".into(), memory_id };
    let mut ids = vec![];
    for s in [mother, child, other] {
        ids.push(root.remember(RememberRequest { subject: Some(s.into()), content: format!("Linkmarker record of {s}"), wait: true, ..Default::default() }).await?.id);
    }
    let secret = root
        .remember(RememberRequest { subject: Some(mother.into()), content: "Linkmarker sealed matter".into(), labels: vec!["sealed".into()], wait: true, ..Default::default() })
        .await?
        .id;
    let mut mia = who(e, PrincipalKind::User, "user:mia", Some("user:mia")).await?;
    mia.who.principal.denied_labels = vec!["sealed".into()];
    let recalls = || mia.recall(RecallRequest { subject: Some(child.into()), query: "Linkmarker".into(), ..Default::default() });
    root.relationship_create(&link("user:mia", "treats", mother)).await?;

    let first = root.link_create(&to(mother, child, Some(ids[0]))).await?;
    root.link_create(&LinkRequest { link_type: "sealed_case".into(), ..to(mother, other, Some(secret)) }).await?;
    let all = root.links(mother).await?.links;
    case("who may read both subjects sees the link", all.len() == 2 && all.contains(&first), format!("{all:?}"));
    let again = root.link_create(&to(mother, child, None)).await?;
    case("the same link again is the stored one", again == first && root.links(mother).await?.links.len() == 2, format!("{again:?}"));

    // A relationship to one end only.
    let got = mia.links(mother).await.map(|l| l.links);
    case("a link to a subject without a relationship is left out", got.as_ref().is_ok_and(|l| l.is_empty()), format!("{got:?}"));
    let got = recalls().await.map(|r| r.hits.len());
    case("a link gives no access", code(&got) == Some(ErrorCode::Forbidden), format!("{got:?}"));
    let got = mia.link_create(&to(mother, other, None)).await;
    case("a link to a subject that can't be read is not made", code(&got) == Some(ErrorCode::Forbidden), format!("{got:?}"));
    let got = (mia.link_remove(&to(mother, child, None)).await, mia.link_remove(&to(mother, "patient:nobody", None)).await);
    case("nor removed, whether it exists or not", code(&got.0) == Some(ErrorCode::Forbidden) && code(&got.1) == Some(ErrorCode::Forbidden), format!("{got:?}"));

    // Reading of the other end is enough to see the link and to make one from the first.
    root.relationship_create(&link("user:mia", "reviews", child)).await?;
    root.relationship_create(&link("user:mia", "reviews", other)).await?;
    let got = mia.links(mother).await.map(|l| l.links);
    case("with a relationship to both it is shown, without the one a sealed record justifies", got.as_ref().is_ok_and(|l| *l == [first.clone()]), format!("{got:?}"));
    let got = recalls().await.map(|r| r.hits.len());
    case("and can be followed", got.as_ref().is_ok_and(|n| *n > 0), format!("{got:?}"));
    let got = mia.link_create(&to(child, mother, None)).await;
    case("a subject that may only be read gets no link", code(&got) == Some(ErrorCode::Forbidden), format!("{got:?}"));
    let got = (mia.link_create(&to(mother, other, Some(ids[1]))).await, mia.link_create(&to(mother, other, Some(secret))).await);
    case(
        "the record that justifies it is the subject's, and one the caller may read",
        code(&got.0) == Some(ErrorCode::InvalidRequest) && code(&got.1) == Some(ErrorCode::NotFound),
        format!("{got:?}"),
    );

    // GOV-09: what a legal hold covers keeps its links.
    let hold = e.hold_place(TENANT, "subject", mother, "matter 2027-1", "counsel").await?;
    let got = root.link_remove(&to(mother, child, None)).await;
    case("the links of a subject under a legal hold stay", code(&got) == Some(ErrorCode::Conflict), format!("{got:?}"));
    e.hold_release(TENANT, hold.id, "counsel").await?;

    // Removal, by hand and with the record that justified it.
    let got = (mia.link_remove(&to(mother, child, None)).await?, mia.link_remove(&to(mother, child, None)).await?);
    case("it is removed once", got.0.removed && !got.1.removed, format!("{got:?}"));
    root.link_create(&to(mother, child, Some(ids[0]))).await?;
    root.forget(ForgetRequest { id: Some(ids[0]), ..Default::default() }).await?;
    let left = root.links(mother).await?.links;
    case("the link goes with its record", left.iter().all(|l| l.linked_subject != child), format!("{left:?}"));
    let events = e.store.audit_log(TENANT, 1000).await?;
    let logged = |action: &str| events.iter().filter(|ev| ev.action == action && ev.subject.as_deref() == Some(mother)).count();
    case("every change is audited once", (logged("subject.link"), logged("subject.unlink")) == (3, 1), format!("{} and {}", logged("subject.link"), logged("subject.unlink")));
    Ok((wrong.is_empty(), format!("{}/{cases} cases", cases - wrong.len()), if wrong.is_empty() { "as the relationships say".into() } else { wrong.join("; ") }))
}

async fn revocation(a: &Engine, b: &Engine) -> Outcome {
    const USERS: usize = 200;
    const TUPLES: usize = 50_000;
    let root = admin(a);
    // A population around the ones that are asked about: 5,000 people in 500 teams.
    let t0 = chrono::Utc::now() - chrono::Duration::hours(1);
    let first = a.store.relationships_changed(TENANT).await?;
    let row = |n: usize, source: String, relation: &str, object: String| {
        json!({
            "id": Uuid::now_v7(), "tenant": TENANT, "source": source, "relation": relation, "object": object,
            "valid_from": t0.timestamp_micros(), "valid_to": null, "purpose": null, "consent": null,
            "created_by": "bench", "created_at": t0.timestamp_micros(), "ended_at": null, "changed": first as usize + n + 1,
        })
    };
    let rows: Vec<serde_json::Value> = (0..TUPLES)
        .map(|n| match n {
            n if n < 5_000 => row(n, format!("user:p{n}"), "member", format!("team:{}", n % 500)),
            n if n < 5_500 => row(n, format!("team:{}", n % 500), "member", format!("ward:{}", n % 50)),
            n if n < 30_000 => row(n, format!("team:{}", n % 500), "treats", format!("patient:c{n}")),
            n => row(n, format!("user:p{}", n % 5_000), "treats", format!("patient:d{n}")),
        })
        .collect();
    for chunk in rows.chunks(5_000) {
        a.store.migration_load("relationship", chunk).await?;
    }
    let decide = |e: &Engine, user: String, subject: String| {
        let (authorizer, req) = (e.authorizer.clone(), AccessRequest::new(Operation::Recall).subject(&subject));
        let who = Identity {
            scopes: PrincipalKind::User.permissions(),
            principal: Principal::new(&user, TENANT, PrincipalKind::User, "bench"),
            user: Some(user),
            key_id: None,
            expires_at: None,
            via: Via::Key,
        };
        async move { authorizer.authorize(&who, &req).await.allowed }
    };
    // Every pair is asked about once: none is cached.
    let (mut times, mut unexpected) = (vec![], 0);
    for n in 0..1_000usize {
        let at = Instant::now();
        // Half are allowed through the person's team, half are somebody else's patients.
        let subject = 5_500 + n * 7 + (n % 500 + 500 - (5_500 + n * 7) % 500) % 500 + n % 2;
        let allowed = decide(b, format!("user:p{n}"), format!("patient:c{subject}")).await;
        times.push(at.elapsed().as_secs_f64() * 1e3);
        unexpected += usize::from(allowed != (n % 2 == 0));
    }
    times.sort_by(f64::total_cmp);
    let p95 = times[times.len() * 95 / 100];

    // Each user is asked about without a pause in the other process while its relationship ends
    // here.
    let mut ids = vec![];
    for n in 0..USERS {
        ids.push(root.relationship_create(&link(&format!("user:r{n}"), "treats", &format!("patient:r{n}"))).await?.id);
    }
    tokio::time::sleep(memhouse_core::rebac::CHECK).await;
    let mut probes = vec![];
    for (n, id) in ids.into_iter().enumerate() {
        let (a, b) = (a.clone(), b.clone());
        let ask = move |e: &Engine| decide(e, format!("user:r{n}"), format!("patient:r{n}"));
        probes.push(tokio::spawn(async move {
            // Spread over two seconds, so that the ends fall anywhere between two readings.
            tokio::time::sleep(Duration::from_millis(n as u64 * 10)).await;
            let before = ask(&b).await;
            admin(&a).relationship_end(&RelationshipFilter { id: Some(id), ..Default::default() }).await?;
            let ended = Instant::now();
            // The other process is asked from this moment on, whatever this one is busy with.
            let there = async {
                // The last answer that still allowed it, and the first that did not.
                let (mut last, mut refused) = (Duration::ZERO, false);
                while ended.elapsed() < LIMIT * 2 {
                    if ask(&b).await {
                        // After a refusal it has to stay refused.
                        if refused {
                            return None;
                        }
                        last = ended.elapsed();
                    } else if refused {
                        return Some(last);
                    } else {
                        refused = true;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                None
            };
            let (here, after) = tokio::join!(ask(&a), there);
            anyhow::Ok((before, here, after))
        }));
    }
    let (mut took, mut never, mut lost, mut still_here) = (vec![], 0, 0, 0);
    for p in probes {
        let (before, here, after) = p.await??;
        lost += usize::from(!before);
        still_here += usize::from(here);
        match after {
            Some(t) => took.push(t),
            None => never += 1,
        }
    }
    took.sort();
    let p99 = took.get((USERS * 99 / 100).min(took.len().saturating_sub(1))).copied().unwrap_or(LIMIT * 2);
    let ok = unexpected == 0 && never == 0 && lost == 0 && still_here == 0 && p99 <= LIMIT && p95 <= UNCACHED_MS;
    Ok((
        ok,
        format!("p99 {} ms, decision p95 {p95:.2} ms", p99.as_millis()),
        format!(
            "{USERS} relationships ended in one process and asked about in another: {never} never stopped counting, {still_here} still counted where they were ended, {lost} did not count before; 1,000 uncached decisions among {TUPLES} relationships: {unexpected} wrong"
        ),
    ))
}

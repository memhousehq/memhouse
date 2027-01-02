// SPDX-License-Identifier: Apache-2.0
//! Access by relationship (G27) over a stored set of relationships: the authorizer against a
//! second, naive one that is written from the rules in docs/api.md, and its conformance kit.

use chrono::{DateTime, Duration, Utc};
use memhouse_core::access::{AccessRequest, Authorizer, Operation};
use memhouse_core::config::AuthorizerKind;
use memhouse_core::identity::{perm, Identity, Principal, PrincipalKind, Via};
use memhouse_core::intake::AuditEntry;
use memhouse_core::rebac::RebacAuthorizer;
use memhouse_core::relations::{Relationship, Right, MAX_MEMBERSHIPS};
use memhouse_core::types::MemoryKind;
use memhouse_core::{Config, Store};
use memhouse_store_sqlite::SqliteStore;
use rand::{rngs::StdRng, RngExt, SeedableRng};
use std::sync::Arc;
use uuid::Uuid;

fn config() -> Config {
    let mut c = Config::default();
    c.access.authorizer = AuthorizerKind::Rebac;
    c.access.relationships.relations.0 = [("treats".to_string(), Right::Write), ("reviews".to_string(), Right::Read)].into();
    c.access.relationships.subjects = vec!["patient:*".into(), "kit:*".into()];
    c.access.relationships.exempt = vec!["agent:sync".into()];
    c
}

fn tuple(tenant: &str, source: &str, relation: &str, object: &str) -> Relationship {
    let now = Utc::now();
    Relationship {
        id: Uuid::now_v7(),
        tenant: tenant.into(),
        source: source.into(),
        relation: relation.into(),
        object: object.into(),
        valid_from: now - Duration::hours(1),
        valid_to: None,
        purpose: None,
        consent: None,
        created_by: "test".into(),
        created_at: now,
        ended_at: None,
        changed: 0,
    }
}

async fn put(store: &SqliteStore, r: &Relationship) {
    let audit = AuditEntry { actor: "test".into(), action: "relationship.create".into(), subject: None, memory_id: None, detail: serde_json::json!({}) };
    store.relationship_put(r, &audit).await.unwrap();
}

/// The authorizer kit, with the relationships it asks for.
#[tokio::test]
async fn passes_the_authorizer_kit() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("m.db"), "").unwrap();
    store.migrate(4, "stub").await.unwrap();
    put(&store, &tuple("kit-tenant", "user:kit-ana", "treats", "kit:case-1")).await;
    let report = memhouse_conformance::run_authorizer_kit(&RebacAuthorizer::new(&config(), Arc::new(store))).await;
    report.assert_passed();
}

/// The rules, written a second time and plainly. It knows nothing of caches, chains or order.
fn expected(all: &[Relationship], users: &[Principal], who: &Identity, req: &AccessRequest, now: DateTime<Utc>) -> bool {
    let op = req.op.unwrap();
    let (subject, kind) = (req.subject.as_deref().unwrap(), req.kinds[0]);
    let matches = |patterns: &[String]| patterns.iter().any(|p| p == "*" || p == subject || (p.ends_with('*') && subject.starts_with(p.trim_end_matches('*'))));
    // Its own grants: permission, subjects, kinds.
    let need = if op == Operation::Recall { perm::READ } else { perm::WRITE };
    let p = &who.principal;
    if !who.scopes.iter().any(|s| s == need) || !matches(&p.subjects) || !(p.kinds.is_empty() || p.kinds.contains(&kind)) {
        return false;
    }
    if p.kind == PrincipalKind::Admin {
        return true;
    }
    // Acting for a user: that user's limits as well, if the user is stored.
    let acting = who.user.as_ref().filter(|u| **u != p.id);
    if let Some(u) = acting {
        if let Some(u) = users.iter().find(|x| x.id == *u) {
            let kinds_meet = p.kinds.is_empty() || u.kinds.is_empty() || p.kinds.iter().any(|k| u.kinds.contains(k));
            if u.disabled_at.is_some() || u.tenant != p.tenant || !(u.id == subject || matches(&u.subjects)) || !(u.kinds.is_empty() || u.kinds.contains(&kind)) || !kinds_meet {
                return false;
            }
        }
    } else if p.id == "agent:sync" {
        return true;
    }
    let seeker = who.user.clone().unwrap_or(p.id.clone());
    if seeker == subject || !subject.starts_with("patient:") {
        return true;
    }
    let live: Vec<&Relationship> = all
        .iter()
        .filter(|r| r.tenant == p.tenant && r.ended_at.is_none() && r.valid_from <= now && r.valid_to.is_none_or(|t| t > now) && (r.purpose.is_none() || r.purpose == req.purpose))
        .collect();
    let mut inside = vec![seeker];
    for _ in 0..MAX_MEMBERSHIPS {
        let more: Vec<String> = live.iter().filter(|r| r.relation == "member" && inside.contains(&r.source)).map(|r| r.object.clone()).collect();
        inside.extend(more);
        inside.sort();
        inside.dedup();
    }
    live.iter().any(|r| inside.contains(&r.source) && r.object == subject && (r.relation == "treats" || (r.relation == "reviews" && op == Operation::Recall)))
}

/// Differential test (G27, ACC-09): decisions through the store and the caches equal the rules
/// above, and an agent never gets what the user it acts for would not. `MEMHOUSE_REBAC_CASES` sets
/// the number of cases; the goal asks for ten million, in a release build.
#[tokio::test]
async fn decisions_equal_the_rules() {
    let cases: u64 = std::env::var("MEMHOUSE_REBAC_CASES").ok().map_or(20_000, |v| v.parse().expect("MEMHOUSE_REBAC_CASES is a number"));
    // Whole worlds are generated once and asked about many times, as the cache has it too.
    let worlds = (cases / 2_000).clamp(10, 400);
    let mut rng = StdRng::seed_from_u64(9);
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteStore::open(&dir.path().join("m.db"), "").unwrap());
    store.migrate(4, "stub").await.unwrap();
    let authorizer = RebacAuthorizer::new(&config(), store.clone());
    let kinds = [MemoryKind::Semantic, MemoryKind::Episodic, MemoryKind::Preference];
    let patterns = [vec!["*"], vec!["*"], vec!["patient:*", "user:*"], vec!["patient:1", "handbook:*"]];
    let (mut done, mut allowed, mut for_a_user) = (0u64, 0u64, 0u64);
    for world in 0..worlds {
        let tenant = format!("t{world}");
        // A principal's id is unique across tenants, so each world has its own users.
        let own = format!("user:{world}.0");
        let subjects = ["patient:1", "patient:2", "patient:3", "handbook:1", own.as_str()];
        let now = Utc::now();
        let mut all = vec![];
        let name = |rng: &mut StdRng| match rng.random_range(0..3) {
            0 => format!("user:{world}.{}", rng.random_range(0..5)),
            1 => ["agent:a", "agent:b"][rng.random_range(0..2)].to_string(),
            _ => format!("team:{}", rng.random_range(0..5)),
        };
        for _ in 0..rng.random_range(4..22) {
            let source = name(&mut rng);
            let mut r = if rng.random_bool(0.5) {
                tuple(&tenant, &source, "member", &format!("team:{}", rng.random_range(0..5)))
            } else {
                tuple(&tenant, &source, ["treats", "reviews", "knows"][rng.random_range(0..3)], subjects[rng.random_range(0..3)])
            };
            // Hours away from now, so that no case turns while the test runs.
            if rng.random_bool(0.15) {
                r.valid_from = now + Duration::hours(12);
            } else if rng.random_bool(0.3) {
                r.valid_to = Some(now + Duration::hours([-1, 12][rng.random_range(0..2)]));
                r.valid_from = now - Duration::hours(2);
            }
            r.purpose = rng.random_bool(0.2).then(|| "referral".to_string());
            r.ended_at = rng.random_bool(0.1).then_some(now);
            if rng.random_bool(0.05) {
                r.tenant = format!("{tenant}-other");
            }
            put(&store, &r).await;
            all.push(r);
        }
        let mut users = vec![];
        for u in 0..4 {
            let mut p = Principal::new(&format!("user:{world}.{u}"), if rng.random_bool(0.05) { "elsewhere" } else { tenant.as_str() }, PrincipalKind::User, "test");
            p.subjects = patterns[rng.random_range(0..4)].iter().map(|s| s.to_string()).collect();
            p.kinds = if rng.random_bool(0.3) { vec![kinds[rng.random_range(0..3)]] } else { vec![] };
            p.disabled_at = rng.random_bool(0.1).then_some(now);
            store.principal_put(&p).await.unwrap();
            users.push(p);
        }
        for _ in 0..cases / worlds {
            let kind = [PrincipalKind::Agent, PrincipalKind::Agent, PrincipalKind::User, PrincipalKind::Admin][rng.random_range(0..4)];
            let pid = match kind {
                PrincipalKind::Agent => ["agent:a", "agent:b", "agent:sync"][rng.random_range(0..3)].to_string(),
                PrincipalKind::User => format!("user:{world}.{}", rng.random_range(0..5)),
                PrincipalKind::Admin => "admin:x".to_string(),
            };
            let mut p = Principal::new(&pid, &tenant, kind, "test");
            p.subjects = patterns[rng.random_range(0..4)].iter().map(|s| s.to_string()).collect();
            p.kinds = if rng.random_bool(0.2) { vec![kinds[rng.random_range(0..3)], MemoryKind::Semantic] } else { vec![] };
            let user = match kind {
                PrincipalKind::User => Some(pid.clone()),
                PrincipalKind::Agent => rng.random_bool(0.6).then(|| format!("user:{world}.{}", rng.random_range(0..5))),
                PrincipalKind::Admin => None,
            };
            let scopes = if rng.random_bool(0.9) { vec![perm::READ.to_string(), perm::WRITE.to_string()] } else { vec![perm::READ.to_string()] };
            let who = Identity { principal: p, user, scopes, key_id: None, expires_at: None, via: Via::Key };
            let mut req = AccessRequest::new([Operation::Recall, Operation::Remember][rng.random_range(0..2)]).subject(subjects[rng.random_range(0..5)]);
            req.kinds = vec![kinds[rng.random_range(0..3)]];
            req.purpose = [None, Some("referral"), Some("audit")][rng.random_range(0..3)].map(String::from);
            let d = authorizer.authorize(&who, &req).await;
            assert_eq!(d.allowed, expected(&all, &users, &who, &req, now), "world {world}: {who:?} {req:?}: {d:?}\n{all:#?}\n{users:#?}");
            allowed += u64::from(d.allowed);
            done += 1;
            // ACC-09: what an agent gets for a user, that user gets too (with the same permissions).
            if let (true, PrincipalKind::Agent, Some(u)) = (d.allowed, kind, who.user.clone()) {
                if let Some(p) = users.iter().find(|p| p.id == u && u != *req.subject.as_ref().unwrap()) {
                    for_a_user += 1;
                    let alone = Identity { principal: p.clone(), ..who.clone() };
                    assert!(authorizer.authorize(&alone, &req).await.allowed, "world {world}: {} got for {u} what {u} would not: {req:?}", who.id());
                }
            }
        }
    }
    assert!(allowed * 5 > done && allowed * 5 < done * 4 && for_a_user * 50 > done, "{allowed} of {done} allowed, {for_a_user} for a user");
}

/// What is not simply allowed or refused.
#[tokio::test]
async fn limits_and_failures() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteStore::open(&dir.path().join("m.db"), "").unwrap());
    store.migrate(4, "stub").await.unwrap();
    let r = tuple("t", "user:ana", "treats", "patient:1");
    put(&store, &r).await;
    let a = RebacAuthorizer::new(&config(), store.clone());
    let identity = |kind: PrincipalKind, id: &str, user: Option<&str>| Identity {
        principal: Principal::new(id, "t", kind, "test"),
        user: user.map(String::from),
        scopes: perm::ALL.iter().map(|s| s.to_string()).collect(),
        key_id: None,
        expires_at: None,
        via: Via::Key,
    };
    let ana = identity(PrincipalKind::User, "user:ana", Some("user:ana"));
    let recall = || AccessRequest::new(Operation::Recall).subject("patient:1");
    // TR-AZ-04: the chain comes with the decision.
    let d = a.authorize(&ana, &recall()).await;
    assert!(d.allowed && d.relationships == [r.id] && d.reasons.iter().any(|w| w.contains(&r.id.to_string())), "{d:?}");
    // TR-AZ-03: a change that is not known here is not decided without it.
    let at = |n| AccessRequest { relationships_at: n, ..recall() };
    assert!(a.authorize(&ana, &at(1)).await.allowed);
    let d = a.authorize(&ana, &at(2)).await;
    assert!(!d.allowed && d.rule == memhouse_core::access::UNDECIDED, "{d:?}");
    // Written by another process: with its number, it counts at once.
    let second = tuple("t", "user:ana", "treats", "patient:2");
    put(&store, &second).await;
    assert!(a.authorize(&ana, &AccessRequest { relationships_at: 2, ..AccessRequest::new(Operation::Recall).subject("patient:2") }).await.allowed);
    // Everything an author wrote reaches subjects nobody asked about.
    let own = AccessRequest { target: Some("user:ana".into()), ..AccessRequest::new(Operation::Forget(memhouse_core::types::ForgetScope::User)) };
    assert_eq!(a.authorize(&ana, &own).await.rule, "relationship");
    assert!(a.authorize(&identity(PrincipalKind::Admin, "admin:x", None), &own).await.allowed);
    // An exempt principal is exempt for itself, not for a user it names.
    assert!(a.authorize(&identity(PrincipalKind::Agent, "agent:sync", None), &recall()).await.allowed);
    assert!(!a.authorize(&identity(PrincipalKind::Agent, "agent:sync", Some("user:bob")), &recall()).await.allowed);
    // The labels denied to the user are denied to its agent.
    let mut p = ana.principal.clone();
    p.denied_labels = vec!["psychiatry".into()];
    store.principal_put(&p).await.unwrap();
    let d = a.authorize(&identity(PrincipalKind::Agent, "agent:a", Some("user:ana")), &recall()).await;
    assert!(d.allowed && d.denied_labels == ["psychiatry"], "{d:?}");
}

/// The configuration refuses what would allow nobody, or something unintended.
#[test]
fn a_configuration_that_names_no_relation_is_refused() {
    let ok = |f: fn(&mut Config)| {
        let mut c = config();
        f(&mut c);
        c.check_floor().is_ok()
    };
    assert!(ok(|_| {}));
    assert!(!ok(|c| c.access.relationships.relations.0.clear()));
    assert!(!ok(|c| {
        c.access.relationships.relations.0.insert("member".into(), Right::Read);
    }));
    assert!(!ok(|c| {
        c.access.relationships.relations.0.insert("Treats".into(), Right::Read);
    }));
    assert!(!ok(|c| c.access.relationships.subjects.clear()));
    assert!(!ok(|c| c.access.relationships.subjects = vec!["pa*ent:1".into()]));
    assert!(ok(|c| {
        c.access.relationships.relations.0.clear();
        c.access.authorizer = AuthorizerKind::Scope;
    }));
}

// SPDX-License-Identifier: Apache-2.0
//! Relationships between principals and subjects, and the evaluator that decides from them
//! (ACC-01, TR-AZ-01, ADR 0005).
//!
//! A [`Relationship`] says that a source stands in a relation to an object. Two sorts exist:
//!
//! - [`MEMBER`] puts a principal, or a group, into a group (a team, a ward, an organisation).
//!   It never gives access by itself.
//! - every other relation leads from a principal or a group to a subject, and gives the rights
//!   that [`Relations`] names for it. A relation without an entry there gives nothing (PR-5).
//!
//! The evaluator is a pure function of the tuples it is given, so both stores decide alike: a
//! store only has to return a superset of the tuples that can matter. It is checked against a
//! second, deliberately naive evaluator in the tests below.

use crate::engine::Engine;
use crate::error;
use crate::intake::AuditEntry;
use chrono::{DateTime, SubsecRound, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

/// The relation that puts a principal or a group into a group.
pub const MEMBER: &str = "member";

/// How many memberships a chain may have (a person in a team in a ward in an organisation is
/// three). The limit bounds the work of one decision; what lies beyond it is denied.
pub const MAX_MEMBERSHIPS: usize = 8;

/// One relationship tuple. It is never changed after it was made, only ended: what was true when
/// a decision was made can be read later (TR-AZ-04).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Relationship {
    pub id: Uuid,
    pub tenant: String,
    /// A principal's id or a group's name.
    pub source: String,
    pub relation: String,
    /// A group for [`MEMBER`], a subject for every other relation.
    pub object: String,
    pub valid_from: DateTime<Utc>,
    /// The first moment it no longer holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_to: Option<DateTime<Utc>>,
    /// If set, the relationship holds only for a request made for this purpose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    /// The consent it rests on. Withdrawing the consent ends every relationship that names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consent: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    /// Since when it is ended, whatever its validity says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
    /// The tenant's change of relationships that made or ended it: 1, 2, 3 and so on.
    pub changed: u64,
}

impl Relationship {
    fn holds(&self, ask: &Ask<'_>) -> bool {
        self.tenant == ask.tenant
            && self.ended_at.is_none()
            && self.valid_from <= ask.at
            && self.valid_to.is_none_or(|t| ask.at < t)
            && self.purpose.as_deref().is_none_or(|p| ask.purpose == Some(p))
    }
}

/// What a relation lets its source do with the subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Right {
    Read,
    /// Writing includes reading: whoever may change a record may see it.
    Write,
}

/// The rights each relation gives. [`MEMBER`] gives none, even if it is listed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Relations(pub BTreeMap<String, Right>);

impl Relations {
    fn gives(&self, relation: &str, right: Right) -> bool {
        relation != MEMBER && self.0.get(relation).is_some_and(|r| *r == Right::Write || right == Right::Read)
    }
}

/// One question: may `principal` use `subject` in this way, at this moment, for this purpose?
#[derive(Debug, Clone, Copy)]
pub struct Ask<'a> {
    pub tenant: &'a str,
    pub principal: &'a str,
    pub subject: &'a str,
    pub right: Right,
    pub purpose: Option<&'a str>,
    pub at: DateTime<Utc>,
}

/// The relationships that allow a request, from the principal to the subject (TR-AZ-04).
#[derive(Debug, Clone, PartialEq)]
pub struct Chain {
    pub ids: Vec<Uuid>,
    /// When the first relationship of the chain ends: a cached decision must not outlive it.
    pub until: Option<DateTime<Utc>>,
}

/// The shortest chain that allows the request, or `None`: denied. The tuples' order does not
/// matter; of equally short chains the one with the smallest ids is returned.
pub fn evaluate(tuples: &[Relationship], relations: &Relations, ask: &Ask<'_>) -> Option<Chain> {
    let mut by_source: HashMap<&str, Vec<&Relationship>> = HashMap::new();
    for t in tuples.iter().filter(|t| t.holds(ask)) {
        by_source.entry(&t.source).or_default().push(t);
    }
    let mut seen: HashSet<&str> = HashSet::from([ask.principal]);
    let mut level: Vec<(&str, Vec<&Relationship>)> = vec![(ask.principal, vec![])];
    for depth in 0..=MAX_MEMBERSHIPS {
        let mut granted: Vec<Vec<&Relationship>> = vec![];
        let mut next: Vec<Vec<&Relationship>> = vec![];
        for (node, path) in &level {
            for t in by_source.get(node).into_iter().flatten() {
                let longer = || path.iter().copied().chain([*t]).collect::<Vec<_>>();
                if t.relation == MEMBER {
                    if depth < MAX_MEMBERSHIPS && !seen.contains(t.object.as_str()) {
                        next.push(longer());
                    }
                } else if t.object == ask.subject && relations.gives(&t.relation, ask.right) {
                    granted.push(longer());
                }
            }
        }
        let ids = |p: &Vec<&Relationship>| p.iter().map(|t| t.id).collect::<Vec<_>>();
        if let Some(best) = granted.iter().min_by_key(|p| ids(p)) {
            return Some(Chain { ids: ids(best), until: best.iter().filter_map(|t| t.valid_to).min() });
        }
        next.sort_by_key(ids);
        level.clear();
        for path in next {
            let group = path[path.len() - 1].object.as_str();
            if seen.insert(group) {
                level.push((group, path));
            }
        }
        if level.is_empty() {
            return None;
        }
    }
    None
}

/// Record a relationship (`POST /v1/relationships`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RelationshipRequest {
    /// A principal's id or a group's name.
    pub source: String,
    /// `member`, or what the source is to the subject: lower-case letters, digits and `_`.
    pub relation: String,
    /// The group (for `member`) or the subject.
    pub object: String,
    /// Defaults to now.
    #[serde(default)]
    pub valid_from: Option<DateTime<Utc>>,
    /// The first moment it no longer holds; absent for no end.
    #[serde(default)]
    pub valid_to: Option<DateTime<Utc>>,
    #[serde(default)]
    pub purpose: Option<String>,
    #[serde(default)]
    pub consent: Option<String>,
}

/// Which relationships: those that match every field given.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RelationshipFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consent: Option<String>,
}

/// A page of a tenant's relationships, newest first.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RelationshipPage {
    pub relationships: Vec<Relationship>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<Uuid>,
}

/// What ending relationships did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RelationshipsEnded {
    /// How many were ended by this call; one that had been ended before is not counted.
    pub ended: u64,
    /// The tenant's newest change of relationships, this one included.
    pub changed: u64,
}

/// A name in a tuple: some text on one line, without the `*` that patterns use elsewhere.
pub(crate) fn name(field: &str, v: &str) -> anyhow::Result<()> {
    if v.is_empty() || v.trim() != v || v.chars().count() > 200 || v.contains('*') || v.chars().any(char::is_control) {
        return Err(error::invalid(format!("{field} is 1 to 200 characters on one line, without '*' and without spaces around it")));
    }
    Ok(())
}

pub(crate) fn relation_name(v: &str) -> anyhow::Result<()> {
    if v.is_empty() || v.len() > 64 || !v.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
        return Err(error::invalid(format!("a relation is 1 to 64 lower-case letters, digits and '_', not {v:?}")));
    }
    Ok(())
}

impl Engine {
    /// Record a relationship (audited as `relationship.create`). No memory record is written
    /// (ACC-02).
    pub async fn relationship_create(&self, tenant: &str, req: &RelationshipRequest, by: &str) -> anyhow::Result<Relationship> {
        name("source", &req.source)?;
        name("object", &req.object)?;
        for (field, v) in [("purpose", &req.purpose), ("consent", &req.consent)] {
            if let Some(v) = v {
                name(field, v)?;
            }
        }
        relation_name(&req.relation)?;
        if req.relation == MEMBER && req.source == req.object {
            return Err(error::invalid("a group is not a member of itself"));
        }
        // Both stores keep microseconds.
        let now = Utc::now().trunc_subsecs(6);
        let valid_from = req.valid_from.map_or(now, |t| t.trunc_subsecs(6));
        let valid_to = req.valid_to.map(|t| t.trunc_subsecs(6));
        if valid_to.is_some_and(|t| t <= valid_from) {
            return Err(error::invalid("valid_to is not after valid_from"));
        }
        let mut r = Relationship {
            id: Uuid::now_v7(),
            tenant: tenant.to_string(),
            source: req.source.clone(),
            relation: req.relation.clone(),
            object: req.object.clone(),
            valid_from,
            valid_to,
            purpose: req.purpose.clone(),
            consent: req.consent.clone(),
            created_by: by.to_string(),
            created_at: now,
            ended_at: None,
            changed: 0,
        };
        let detail = json!({
            "relationship": r.id, "source": r.source, "relation": r.relation, "object": r.object,
            "valid_from": r.valid_from, "valid_to": r.valid_to, "purpose": r.purpose, "consent": r.consent,
        });
        let subject = (r.relation != MEMBER).then(|| r.object.clone());
        let audit = AuditEntry { actor: by.to_string(), action: "relationship.create".into(), subject, memory_id: None, detail };
        r.changed = self.store.relationship_put(&r, &audit).await?;
        self.authorizer.relationships_changed(tenant);
        Ok(r)
    }

    /// A page of a tenant's relationships, newest first; ended ones only if asked for.
    pub async fn relationship_list(&self, tenant: &str, filter: &RelationshipFilter, ended: bool, limit: usize, cursor: Option<Uuid>) -> anyhow::Result<RelationshipPage> {
        let limit = limit.clamp(1, 1000);
        let mut relationships = self.store.relationships(tenant, filter, ended, cursor, limit + 1).await?;
        let more = relationships.len() > limit;
        relationships.truncate(limit);
        let next_cursor = relationships.last().filter(|_| more).map(|r| r.id);
        Ok(RelationshipPage { relationships, next_cursor })
    }

    /// End every relationship that matches, now (audited as `relationship.end`): one by its id,
    /// those of a source or an object, or those that rest on a consent that was withdrawn.
    pub async fn relationship_end(&self, tenant: &str, filter: &RelationshipFilter, by: &str) -> anyhow::Result<RelationshipsEnded> {
        if filter.id.is_none() && filter.source.is_none() && filter.object.is_none() && filter.consent.is_none() {
            return Err(error::invalid("name an id, a source, an object or a consent: a relation alone would end it for everybody"));
        }
        let audit = AuditEntry { actor: by.to_string(), action: "relationship.end".into(), subject: None, memory_id: None, detail: json!({ "match": filter }) };
        let done = self.store.relationships_end(tenant, filter, &audit).await?;
        self.authorizer.relationships_changed(tenant);
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};
    use rand::{rngs::StdRng, RngExt, SeedableRng};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
    }

    fn rel(n: u128, source: &str, relation: &str, object: &str) -> Relationship {
        Relationship {
            id: Uuid::from_u128(n),
            tenant: "t".into(),
            source: source.into(),
            relation: relation.into(),
            object: object.into(),
            valid_from: t0(),
            valid_to: None,
            purpose: None,
            consent: None,
            created_by: "admin".into(),
            created_at: t0(),
            ended_at: None,
            changed: 0,
        }
    }

    fn relations() -> Relations {
        Relations(BTreeMap::from([("treats".into(), Right::Write), ("reviews".into(), Right::Read), (MEMBER.into(), Right::Write)]))
    }

    fn ask(right: Right) -> Ask<'static> {
        Ask { tenant: "t", principal: "user:ana", subject: "customer:1", right, purpose: None, at: t0() + Duration::hours(5) }
    }

    fn ids(c: Option<Chain>) -> Option<Vec<u128>> {
        c.map(|c| c.ids.iter().map(|i| i.as_u128()).collect())
    }

    #[test]
    fn a_chain_through_groups_allows_and_is_returned() {
        let r = relations();
        let mut ts = vec![rel(1, "user:ana", MEMBER, "team:red"), rel(2, "team:red", MEMBER, "ward:3"), rel(3, "ward:3", "treats", "customer:1")];
        ts[1].valid_to = Some(t0() + Duration::hours(6));
        let c = evaluate(&ts, &r, &ask(Right::Write)).unwrap();
        assert_eq!((c.ids.len(), c.until), (3, ts[1].valid_to));
        // The end is exclusive, the start inclusive.
        let at = |h| Ask { at: t0() + Duration::hours(h), ..ask(Right::Write) };
        assert!(evaluate(&ts, &r, &at(6)).is_none() && evaluate(&ts, &r, &at(0)).is_some() && evaluate(&ts, &r, &at(-1)).is_none());
        // A shorter chain wins.
        ts.push(rel(9, "user:ana", "reviews", "customer:1"));
        assert_eq!(ids(evaluate(&ts, &r, &ask(Right::Read))), Some(vec![9]));
        assert_eq!(ids(evaluate(&ts, &r, &ask(Right::Write))), Some(vec![1, 2, 3]));
    }

    #[test]
    fn what_is_not_named_is_denied() {
        let r = relations();
        let denied = |ts: &[Relationship], a: Ask<'_>| assert!(evaluate(ts, &r, &a).is_none());
        denied(&[], ask(Right::Read));
        denied(&[rel(1, "user:ana", "knows", "customer:1")], ask(Right::Read));
        denied(&[rel(1, "user:ana", MEMBER, "customer:1")], ask(Right::Read));
        denied(&[rel(1, "user:ana", "reviews", "customer:1")], ask(Right::Write));
        let one = [rel(1, "user:ana", "treats", "customer:1")];
        denied(&one, Ask { tenant: "other", ..ask(Right::Read) });
        denied(&one, Ask { subject: "customer:2", ..ask(Right::Read) });
        let mut bound = one.to_vec();
        bound[0].purpose = Some("referral".into());
        denied(&bound, ask(Right::Read));
        denied(&bound, Ask { purpose: Some("audit"), ..ask(Right::Read) });
        assert!(evaluate(&bound, &r, &Ask { purpose: Some("referral"), ..ask(Right::Read) }).is_some());
    }

    #[test]
    fn cycles_end_and_depth_is_bounded() {
        let r = relations();
        let chain = |n: usize| {
            let mut ts = vec![rel(1, "user:ana", MEMBER, "g:1")];
            ts.extend((1..n).map(|i| rel(i as u128 + 1, &format!("g:{i}"), MEMBER, &format!("g:{}", i + 1))));
            ts.push(rel(99, &format!("g:{n}"), "treats", "customer:1"));
            ts.push(rel(100, &format!("g:{n}"), MEMBER, "g:1"));
            ts
        };
        assert!(evaluate(&chain(MAX_MEMBERSHIPS), &r, &ask(Right::Read)).is_some());
        assert!(evaluate(&chain(MAX_MEMBERSHIPS + 1), &r, &ask(Right::Read)).is_none());
    }

    /// The reference: grow the set of groups by scanning every tuple, then look for a grant. It
    /// shares no code with the evaluator, the checks of a tuple included.
    fn reference(ts: &[Relationship], relations: &Relations, a: &Ask<'_>) -> bool {
        let live = |t: &Relationship| {
            if t.tenant != a.tenant || t.ended_at.is_some() || a.at < t.valid_from {
                return false;
            }
            if let Some(end) = t.valid_to {
                if a.at >= end {
                    return false;
                }
            }
            match (&t.purpose, a.purpose) {
                (None, _) => true,
                (Some(p), Some(q)) => p == q,
                (Some(_), None) => false,
            }
        };
        let mut inside = vec![a.principal.to_string()];
        for _ in 0..MAX_MEMBERSHIPS {
            let mut grown = inside.clone();
            for t in ts {
                if live(t) && t.relation == "member" && inside.contains(&t.source) {
                    grown.push(t.object.clone());
                }
            }
            grown.sort();
            grown.dedup();
            inside = grown;
        }
        ts.iter().any(|t| {
            live(t)
                && t.object == a.subject
                && inside.contains(&t.source)
                && t.relation != "member"
                && match relations.0.get(&t.relation) {
                    Some(Right::Write) => true,
                    Some(Right::Read) => a.right == Right::Read,
                    None => false,
                }
        })
    }

    /// Differential test (G27): the evaluator agrees with the reference on generated cases, and
    /// every chain it returns is itself enough. `MEMHOUSE_REBAC_CASES` sets the number; the goal
    /// asks for ten million, in a release build.
    #[test]
    fn agrees_with_the_reference() {
        let cases: u64 = std::env::var("MEMHOUSE_REBAC_CASES").ok().map_or(20_000, |v| v.parse().expect("MEMHOUSE_REBAC_CASES is a number"));
        let r = relations();
        let who = ["user:a", "user:b", "g:1", "g:2", "g:3", "g:4", "customer:1"];
        let rels = [MEMBER, MEMBER, MEMBER, "treats", "reviews", "knows"];
        let purposes = [None, None, None, Some("x"), Some("y")];
        let mut rng = StdRng::seed_from_u64(27);
        let (mut allowed, mut indirect, mut done) = (0u64, 0u64, 0u64);
        while done < cases {
            let ts: Vec<Relationship> = (0..rng.random_range(0..14))
                .map(|n| {
                    let relation = rels[rng.random_range(0..rels.len())];
                    let object = if relation == MEMBER { who[rng.random_range(2..who.len())] } else { ["customer:1", "customer:2"][rng.random_range(0..2)] };
                    let mut t = rel(n, who[rng.random_range(0..6)], relation, object);
                    if rng.random_bool(0.05) {
                        t.tenant = "other".into();
                    }
                    t.ended_at = rng.random_bool(0.05).then(t0);
                    t.valid_from = t0() + Duration::hours(rng.random_range(0..4));
                    t.valid_to = rng.random_bool(0.4).then(|| t0() + Duration::hours(rng.random_range(2..9)));
                    t.purpose = purposes[rng.random_range(0..purposes.len())].map(String::from);
                    t
                })
                .collect();
            for _ in 0..20 {
                let a = Ask {
                    tenant: "t",
                    principal: who[rng.random_range(0..2)],
                    subject: ["customer:1", "customer:2"][rng.random_range(0..2)],
                    right: [Right::Read, Right::Write][rng.random_range(0..2)],
                    purpose: purposes[rng.random_range(0..purposes.len())],
                    at: t0() + Duration::hours(rng.random_range(0..9)),
                };
                let got = evaluate(&ts, &r, &a);
                assert_eq!(got.is_some(), reference(&ts, &r, &a), "{a:?} on {ts:#?}");
                if let Some(c) = got {
                    allowed += 1;
                    indirect += u64::from(c.ids.len() > 1);
                    let only: Vec<Relationship> = ts.iter().filter(|t| c.ids.contains(&t.id)).cloned().collect();
                    assert!(reference(&only, &r, &a), "the chain {c:?} does not allow {a:?}");
                    assert!(c.until.is_none_or(|u| u > a.at));
                }
                done += 1;
            }
        }
        // The cases must exercise both answers, and chains through groups.
        assert!(allowed * 20 > done && allowed < done / 2 && indirect * 10 > allowed, "{allowed} allowed, {indirect} indirect of {done}");
    }
}

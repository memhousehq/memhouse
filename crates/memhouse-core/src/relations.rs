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

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

/// The relation that puts a principal or a group into a group.
pub const MEMBER: &str = "member";

/// How many memberships a chain may have (a person in a team in a ward in an organisation is
/// three). The limit bounds the work of one decision; what lies beyond it is denied.
pub const MAX_MEMBERSHIPS: usize = 8;

/// One relationship tuple.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
}

impl Relationship {
    fn holds(&self, ask: &Ask<'_>) -> bool {
        self.tenant == ask.tenant && self.valid_from <= ask.at && self.valid_to.is_none_or(|t| ask.at < t) && self.purpose.as_deref().is_none_or(|p| ask.purpose == Some(p))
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
            if t.tenant != a.tenant || a.at < t.valid_from {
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

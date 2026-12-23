// SPDX-License-Identifier: Apache-2.0
//! Which extra excerpts bring a count or list question the evidence it lacks (roadmap G26).
//!
//! A question such as "how many weddings did I attend" is answered wrong when one instance is
//! missing from the context. This compares, without a model, the ways to spend more tokens on
//! it: for the questions the language pack reads as a count or a list, the share of the labelled
//! evidence messages that the best-ranked excerpts hold, and what each way of adding excerpts
//! within the same token allowance makes of it. `memhouse bench run --evidence` runs it.

use crate::datasets::Question;
use memhouse_core::engine::vector_text;
use memhouse_core::pack::approx_tokens;
use memhouse_core::types::{Hit, Memory};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

/// Extra tokens, as a share of what the best-ranked excerpts take.
const ALLOWANCES: [(&str, f64); 2] = [("+50%", 0.5), ("+100%", 1.0)];

fn refs(m: &Memory) -> impl Iterator<Item = &str> {
    m.turn_ref.as_deref().unwrap_or("").split(',').filter(|r| !r.is_empty())
}

fn place(m: &Memory) -> Option<(&str, i64)> {
    Some((m.session_id.as_deref()?, m.metadata["round"].as_i64()?))
}

/// The excerpts `from` offers that fit in `allowance` tokens, in its order; one that does not
/// fit is passed over, as the token budget of a recall does. Added excerpts are given in the
/// answer context up to the end of their vector's text, so that is what they cost.
fn fill<'a>(from: impl Iterator<Item = &'a Memory>, base: &HashSet<Uuid>, allowance: usize) -> Vec<&'a Memory> {
    let (mut left, mut seen, mut out) = (allowance, base.clone(), vec![]);
    for m in from {
        let cost = approx_tokens(vector_text(m));
        if cost <= left && seen.insert(m.id) {
            left -= cost;
            out.push(m);
        }
    }
    out
}

/// The coverage of `q`'s evidence messages by the `k` best-ranked excerpts and by each way of
/// adding to them. `rounds` holds every stored round of the subject, `whole` is how many of the
/// best-ranked excerpts the answer context gives whole. Empty for a question without labelled
/// messages.
pub fn coverage(q: &Question, hits: &[Hit], rounds: &[Memory], k: usize, whole: usize) -> BTreeMap<String, f64> {
    let evidence: HashSet<&str> = q.evidence_turns.iter().map(String::as_str).collect();
    let mut out = BTreeMap::new();
    if evidence.is_empty() {
        return out;
    }
    let ranked: Vec<&Memory> = hits.iter().map(|h| &h.memory).filter(|m| place(m).is_some()).collect();
    let (base, below) = ranked.split_at(k.min(ranked.len()));
    let ids: HashSet<Uuid> = base.iter().map(|m| m.id).collect();
    let sessions: HashSet<&str> = base.iter().filter_map(|m| m.session_id.as_deref()).collect();
    let tokens: usize = base.iter().enumerate().map(|(i, m)| approx_tokens(if whole == 0 || i < whole { &m.content } else { vector_text(m) })).sum();
    let at: HashMap<(&str, i64), &Memory> = rounds.iter().filter_map(|m| Some((place(m)?, m))).collect();
    let mut record = |name: &str, added: &[&Memory]| {
        let held: HashSet<&str> = base.iter().chain(added).flat_map(|m| refs(m)).filter(|r| evidence.contains(r)).collect();
        out.insert(format!("evidence/share/{name}"), held.len() as f64 / evidence.len() as f64);
        out.insert(format!("evidence/all/{name}"), (held.len() == evidence.len()) as u8 as f64);
    };
    record("base", &[]);
    for (label, share) in ALLOWANCES {
        let allowance = (tokens as f64 * share) as usize;
        let found = |m: &&&Memory| m.session_id.as_deref().is_some_and(|s| sessions.contains(s));
        // The next excerpts in rank order: what a larger k gives.
        record(&format!("next ranked {label}"), &fill(below.iter().copied(), &ids, allowance));
        // The next in rank order from the sessions already found, and from the others.
        record(&format!("found sessions {label}"), &fill(below.iter().filter(found).copied(), &ids, allowance));
        // One excerpt of each session not found yet, the best-ranked, then their others.
        let mut met: HashSet<&str> = HashSet::new();
        let (first, rest): (Vec<&Memory>, Vec<&Memory>) = below.iter().filter(|m| !found(m)).copied().partition(|m| m.session_id.as_deref().is_some_and(|s| met.insert(s)));
        record(&format!("new sessions {label}"), &fill(first.into_iter().chain(rest), &ids, allowance));
        // The rounds just after and just before each excerpt, best-ranked excerpt first.
        let beside = base.iter().filter_map(|m| place(m)).flat_map(|(s, r)| [(s, r + 1), (s, r - 1)]).filter_map(|p| at.get(&p).copied());
        record(&format!("neighbours {label}"), &fill(beside, &ids, allowance));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(session: &str, n: i64, turn: &str) -> Memory {
        serde_json::from_value(serde_json::json!({
            "id": Uuid::now_v7(), "tenant": "t", "subject": "s", "kind": "episodic", "status": "committed",
            "content": "x".repeat(40), "session_id": session, "turn_ref": turn, "metadata": { "round": n },
            "valid_from": "2026-01-01T00:00:00Z", "created_at": "2026-01-01T00:00:00Z", "confidence": 1.0,
            "source": "bench", "labels": [], "tags": []
        }))
        .expect("a memory")
    }

    #[test]
    fn each_way_of_adding_excerpts_is_held_to_the_same_allowance() {
        let rounds: Vec<Memory> = [("a", 0, "a0"), ("a", 1, "a1"), ("a", 2, "a2"), ("b", 0, "b0"), ("c", 0, "c0")].iter().map(|(s, n, t)| round(s, *n, t)).collect();
        let hit = |i: usize| -> Hit { serde_json::from_value(serde_json::json!({ "memory": rounds[i], "score": 1.0 })).expect("a hit") };
        // Ranked: a0 and b0 (the base), then a2, c0. Evidence: a0, a1 and c0.
        let hits = [hit(0), hit(3), hit(2), hit(4)];
        let q = Question { evidence_turns: vec!["a0".into(), "a1".into(), "c0".into()], ..Default::default() };
        let c = coverage(&q, &hits, &rounds, 2, 3);
        let share = |n: &str| (c[&format!("evidence/share/{n}")] * 3.0).round() as i64;
        assert_eq!(share("base"), 1);
        // Half of two excerpts' tokens is room for one more.
        assert_eq!((share("next ranked +50%"), share("found sessions +50%"), share("new sessions +50%"), share("neighbours +50%")), (1, 1, 2, 2));
        assert_eq!((share("next ranked +100%"), share("neighbours +100%")), (2, 2));
        assert_eq!(c["evidence/all/next ranked +100%"], 0.0);
        assert!(coverage(&Question::default(), &hits, &rounds, 2, 3).is_empty(), "no labelled messages: not scored");
    }
}

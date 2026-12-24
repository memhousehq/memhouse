// SPDX-License-Identifier: Apache-2.0
//! Re-embedding every stored memory with another model (or passage prefix), in place (TR-MS-04).
//!
//! New vectors are written next to the current ones while the old model keeps serving, then one
//! short transaction checks that nothing is left and switches. A run can be interrupted and
//! resumed, or aborted before the switch without touching the current vectors.

use crate::engine::{content_hash, Engine};
use crate::eval::{compare, EvalTrigger, GateFinding, StoredSuite};
use crate::intake::AuditEntry;
use crate::policy::GateInputs;
use crate::template_install::{same_suites, PolicyBase};
use crate::traits::EmbedKind;
use crate::types::*;
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;

#[derive(Debug, Clone, serde::Serialize)]
pub struct ReembedReport {
    pub from: EmbeddingIdentity,
    pub to: EmbeddingIdentity,
    /// Records embedded by this run (an interrupted run's records are not counted again).
    pub records: u64,
    pub second_vectors: u64,
    /// Second vectors whose text couldn't be recovered exactly; those records keep one vector.
    pub second_vectors_dropped: u64,
    pub passes: u32,
    /// From the start to the end, the wait for the switch included.
    pub seconds: f64,
}

pub enum Outcome {
    /// The database already uses the configured embedder.
    Current(EmbeddingIdentity),
    Done(ReembedReport),
}

/// How the next model does on the tenants' evaluation suites, next to the current one.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Trial {
    /// Names this run of the gate in the audit log: in every tenant's `embedding.gate`, and in
    /// the `embedding.reembed` of the switch it allowed.
    pub id: Uuid,
    /// What the database held, and the other model was compared with.
    pub from: EmbeddingIdentity,
    pub to: EmbeddingIdentity,
    pub tenants: Vec<TenantTrial>,
}

/// The gate's part of one tenant: what was replayed, and what came of it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TenantTrial {
    pub tenant: String,
    /// The suites and the policy the models were compared on.
    #[serde(skip)]
    pub inputs: GateInputs,
    /// One comparison for each metric of each suite.
    pub findings: Vec<GateFinding>,
}

impl TenantTrial {
    pub fn passed(&self) -> bool {
        self.findings.iter().all(|f| f.passed)
    }
}

impl Trial {
    pub fn passed(&self) -> bool {
        self.tenants.iter().all(TenantTrial::passed)
    }
    /// Suites replayed, of all tenants.
    pub fn suites(&self) -> usize {
        self.tenants.iter().map(|t| t.inputs.suites.len()).sum()
    }
    pub fn findings(&self) -> impl Iterator<Item = (&str, &GateFinding)> {
        self.tenants.iter().flat_map(|t| t.findings.iter().map(|f| (t.tenant.as_str(), f)))
    }
    /// Whether the re-embedding may go on: an error when a suite did worse than the limits
    /// allow, unless the operator says to go on anyway.
    pub fn allow(&self, force: bool) -> anyhow::Result<Allowed<'_>> {
        let failed = self.findings().filter(|(_, f)| !f.passed).count();
        anyhow::ensure!(failed == 0 || force, "{failed} metric(s) of the tenants' evaluation suites fell past the limits of [eval] with the new model; nothing was changed");
        Ok(Allowed { trial: self, forced: force })
    }
    /// Tell each tenant how its own suites did (`embedding.gate`), in its own audit log: another
    /// tenant's name, suites and scores are not its auditors' to read.
    pub async fn audit(&self, engine: &Engine, actor: &str, force: bool) -> anyhow::Result<()> {
        for t in &self.tenants {
            let detail = serde_json::json!({
                "gate": self.id,
                "from": self.from,
                "to": self.to,
                "passed": t.passed(),
                "forced": force,
                "suites": t.inputs.suites.iter().map(|(name, hash)| serde_json::json!({ "name": name, "hash": hash })).collect::<Vec<_>>(),
                "policy": t.inputs.compared_with.flatten().and_then(|b| b.version),
                "findings": t.findings,
            });
            engine.store.audit(actor, "embedding.gate", &t.tenant, None, None, detail).await?;
        }
        Ok(())
    }
}

/// A gate that let the change go on ([`Trial::allow`]).
#[derive(Debug, Clone, Copy)]
pub struct Allowed<'a> {
    trial: &'a Trial,
    forced: bool,
}

/// What the switch depends on and what it leaves in the audit log, both in its own transaction.
#[derive(Debug, Clone, Default)]
pub struct SwitchTerms {
    /// Each tenant with evaluation suites, and what the gate compared the models on: the switch
    /// is a conflict ([`gate_changed`]) unless that is still so of exactly these tenants. `None`:
    /// no gate ran, or the operator goes on whatever it says.
    pub gate: Option<Vec<(String, GateInputs)>>,
    /// What the gate compared the new model with: the switch is a conflict
    /// ([`baseline_changed`]) when the database holds something else. `None` as for `gate`.
    pub from: Option<EmbeddingIdentity>,
    /// The tenant of the event, and the event.
    pub audit: Option<(String, AuditEntry)>,
}

/// The first tenant whose suites or active policy are not what the gate read, for a store's
/// check of [`SwitchTerms::gate`]: `suites` are all registered ones, as (tenant, name, hash), and
/// `base` the last activation of each tenant of `gate`, in its order.
pub fn gate_moved(gate: &[(String, GateInputs)], suites: &[(String, String, String)], base: &[Option<PolicyBase>]) -> Option<String> {
    if let Some((new, ..)) = suites.iter().find(|(t, ..)| !gate.iter().any(|(g, _)| g == t)) {
        return Some(new.clone());
    }
    let same = |(i, (tenant, read)): (usize, &(String, GateInputs))| {
        let now: Vec<(String, String)> = suites.iter().filter(|(t, ..)| t == tenant).map(|(_, n, h)| (n.clone(), h.clone())).collect();
        let moved = !same_suites(&read.suites, &now) || read.compared_with.is_some_and(|b| base.get(i) != Some(&b));
        moved.then(|| tenant.clone())
    };
    gate.iter().enumerate().find_map(same)
}

/// The conflict of a switch whose gate no longer says anything about `tenant`.
pub fn gate_changed(tenant: &str) -> anyhow::Error {
    crate::error::conflict(format!(
        "the database was not switched: the evaluation suites or the active policy of tenant {tenant} changed after the quality gate had compared the models. Run `memhouse reembed` again: the gate looks at what is there now, and no record is embedded twice"
    ))
}

/// The conflict of a gate that compared the new model with `compared`, which is not (or no
/// longer) what the database `holds`.
pub fn baseline_changed(compared: &EmbeddingIdentity, holds: Option<&EmbeddingIdentity>) -> anyhow::Error {
    crate::error::conflict(format!(
        "the database was not switched: the quality gate compares the new model with {compared}, and the database holds {}. Put what it holds in [embedding] and run `memhouse reembed` again",
        holds.map(|h| h.to_string()).unwrap_or_else(|| "no model".into())
    ))
}

/// A tenant's evaluation suites as they were read once, for the gate to replay.
#[derive(Debug, Clone)]
pub struct TenantSuites {
    pub tenant: String,
    pub suites: Vec<StoredSuite>,
}

/// Every tenant's evaluation suites, as they are now. One that changes or is added later is not
/// replayed; the switch then finds that the gate did not see it ([`gate_changed`]).
pub async fn suites(engine: &Engine) -> anyhow::Result<Vec<TenantSuites>> {
    let mut out = vec![];
    for tenant in engine.store.eval_tenants().await? {
        let suites = engine.store.eval_suites(&tenant).await?;
        out.push(TenantSuites { tenant, suites });
    }
    Ok(out)
}

/// The quality gate of a model change (TR-MS-04, QUAL-05): replay every suite of every tenant of
/// `engine`'s database with both models, under the tenant's active policy, and compare them by
/// the limits of `[eval]`. The suites are `replayed` ([`suites`]) and no others: what an operator
/// agreed to send to a model's provider is what is sent. `current` and `next` are engines on empty stores of the same kind, one
/// per model, so that nothing but the model differs and nothing is written to the database.
pub async fn trial(engine: &Engine, replayed: Vec<TenantSuites>, current: &Engine, next: &Engine) -> anyhow::Result<Trial> {
    let limits = engine.cfg.eval.limits();
    let from = target(current);
    let held = engine.store.embedding_identity().await?.0;
    if held.as_ref() != Some(&from) {
        return Err(baseline_changed(&from, held.as_ref()));
    }
    let mut out = Trial { id: Uuid::now_v7(), from, to: target(next), tenants: vec![] };
    for TenantSuites { tenant, suites } in replayed {
        // Read, and not `policy_for`, which records the policy in the database it is asked of.
        let (base, active) = engine.policy_base(&tenant).await?.ok_or_else(|| gate_changed(&tenant))?;
        let policy = Arc::new(engine.policy_running(&tenant, active.as_ref()));
        let inputs = GateInputs { suites: suites.iter().map(|s| (s.name.clone(), s.hash.clone())).collect(), compared_with: Some(base), replays: vec![] };
        let mut findings = vec![];
        for s in suites {
            let before = current.eval_replay(&tenant, &s.suite, Some(policy.clone()), EvalTrigger::ModelChange).await?;
            let after = next.eval_replay(&tenant, &s.suite, Some(policy.clone()), EvalTrigger::ModelChange).await?;
            findings.extend(compare(&s.name, &before.metrics, &after.metrics, &limits));
        }
        out.tenants.push(TenantTrial { tenant, inputs, findings });
    }
    Ok(out)
}

/// The identity the engine's configuration would write with.
pub fn target(engine: &Engine) -> EmbeddingIdentity {
    EmbeddingIdentity { embedder: engine.embedder.id().to_string(), dim: engine.embedder.dim(), passage_prefix: engine.cfg.embedding.passage_prefix.clone().unwrap_or_default() }
}

/// Recover the user-only text a round's second vector was made from. The round's content is
/// `role: text` lines starting with the user's message; the candidate whose hash (with the
/// passage prefix used then) equals the stored key is the exact text, so nothing is guessed.
pub fn recover_focus(content: &str, alt_hash: &str, prefixes: &[&str]) -> Option<String> {
    let first = content.find(": ")? + 2;
    let body = &content[first..];
    let ends = body.match_indices('\n').map(|(i, _)| i).chain(std::iter::once(body.len()));
    for end in ends {
        let candidate = body[..end].trim();
        for p in prefixes {
            if content_hash(&format!("{p}{candidate}")) == alt_hash {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

/// Re-embed every record with the engine's embedder. `gate` is the decision this is done under, if
/// the quality gate ran. `progress(done, total)` is called per batch.
pub async fn run(engine: &Engine, actor: &str, batch: usize, gate: Option<Allowed<'_>>, mut progress: impl FnMut(u64, u64)) -> anyhow::Result<Outcome> {
    let start = Instant::now();
    let to = target(engine);
    let (current, pending) = engine.store.embedding_identity().await?;
    let from = current.ok_or_else(|| anyhow::anyhow!("this database has no memories yet (run `memhouse init` first)"))?;
    if let Some(p) = &pending {
        if *p != to {
            anyhow::bail!("an unfinished re-embedding to {p} exists; finish it with that configuration, or run `memhouse reembed --abort`");
        }
    } else if from == to {
        return Ok(Outcome::Current(from));
    }
    // Here so that nothing is embedded in vain; the switch looks again.
    if let Some(g) = gate.filter(|g| !g.forced && g.trial.from != from) {
        return Err(baseline_changed(&g.trial.from, Some(&from)));
    }
    if let Some(g) = gate.filter(|g| !g.forced && g.trial.to != to) {
        return Err(crate::error::conflict(format!("the database was not switched: the quality gate was run for {}, not for {to}", g.trial.to)));
    }
    let est = engine.store.reembed_estimate().await?;
    engine.store.reembed_begin(&to).await?;
    let total = est.records;
    let mut done = est.done;
    progress(done, total);
    let mut prefixes: Vec<&str> = vec![];
    for p in [from.passage_prefix.as_str(), to.passage_prefix.as_str(), ""] {
        if !prefixes.contains(&p) {
            prefixes.push(p);
        }
    }
    let (mut records, mut seconds, mut dropped) = (0u64, 0u64, 0u64);
    let mut passes = 0;
    loop {
        passes += 1;
        let mut after = None;
        loop {
            let rows = engine.store.reembed_pending(after, batch.max(1)).await?;
            let Some(last) = rows.last() else { break };
            after = Some(last.id);
            let mut texts: Vec<String> = rows.iter().map(|r| format!("{}{}", to.passage_prefix, r.content)).collect();
            let n = texts.len();
            // (row index, new cache key) for rounds whose second vector is rebuilt.
            let mut alts = vec![];
            for (i, r) in rows.iter().enumerate() {
                let Some(h) = &r.alt_hash else { continue };
                match recover_focus(&r.content, h, &prefixes) {
                    Some(f) => {
                        let text = format!("{}{f}", to.passage_prefix);
                        alts.push((i, content_hash(&text)));
                        texts.push(text);
                    }
                    None => dropped += 1,
                }
            }
            let mut vecs = engine.embedder.embed(&texts, EmbedKind::Passage).await?;
            anyhow::ensure!(vecs.len() == texts.len(), "embedder returned {} vectors for {} texts", vecs.len(), texts.len());
            let alt_vecs = vecs.split_off(n);
            let mut out: Vec<ReembedVectors> = rows.iter().zip(vecs).map(|(r, v)| ReembedVectors { id: r.id, embedding: v, alt: None }).collect();
            for ((i, h), v) in alts.into_iter().zip(alt_vecs) {
                out[i].alt = Some((h, v));
                seconds += 1;
            }
            engine.store.reembed_write(&to, &out).await?;
            records += out.len() as u64;
            done += out.len() as u64;
            progress(done, total.max(done));
        }
        // Writers that kept the old model during the pass leave a few records behind; another
        // pass picks them up. The switch itself refuses while anything is pending.
        let mut report =
            ReembedReport { from: from.clone(), to: to.clone(), records, second_vectors: seconds, second_vectors_dropped: dropped, passes, seconds: start.elapsed().as_secs_f64() };
        match engine.store.reembed_cutover(&to, &switch_terms(engine, actor, gate, &report)?).await? {
            None => {
                // The audit event says how long it took up to the switch, being written in it.
                report.seconds = start.elapsed().as_secs_f64();
                return Ok(Outcome::Done(report));
            }
            Some(left) if passes >= pass_limit(left, batch) => {
                anyhow::bail!("{left} records keep arriving from writers on the old model; stop them and run `memhouse reembed` again (progress is kept)")
            }
            Some(_) => continue,
        }
    }
}

/// After how many passes a run gives up. Records that keep arriving faster than they are
/// embedded are not caught up with; a few that came while the switch waited for its lock cost
/// next to nothing to embed, and the next attempt may find a quiet moment.
fn pass_limit(left: u64, batch: usize) -> u32 {
    if left > batch.max(1) as u64 {
        10
    } else {
        100
    }
}

/// The conditions of the switch, and its audit event (`embedding.reembed`), which names the gate
/// it was made under. Of the tenants it says only how many: it is in the operator's own log.
fn switch_terms(engine: &Engine, actor: &str, gate: Option<Allowed<'_>>, report: &ReembedReport) -> anyhow::Result<SwitchTerms> {
    let mut detail = serde_json::to_value(report)?;
    // Written by the switch itself, so without the time that took.
    if let Some(d) = detail.as_object_mut() {
        d.remove("seconds");
        d.insert("seconds_before_switch".into(), serde_json::json!(report.seconds));
    }
    detail["gate"] = match gate {
        None => serde_json::Value::Null,
        Some(Allowed { trial, forced }) => {
            serde_json::json!({ "id": trial.id, "passed": trial.passed(), "forced": forced, "suites": trial.suites(), "tenants": trial.tenants.len() })
        }
    };
    Ok(SwitchTerms {
        gate: gate.filter(|g| !g.forced).map(|g| g.trial.tenants.iter().map(|t| (t.tenant.clone(), t.inputs.clone())).collect()),
        from: gate.filter(|g| !g.forced).map(|g| g.trial.from.clone()),
        audit: Some((engine.cfg.memory.tenant.clone(), AuditEntry { actor: actor.into(), action: "embedding.reembed".into(), subject: None, memory_id: None, detail })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::build_rounds;

    fn msg(role: &str, content: &str) -> Message {
        Message { role: role.into(), content: content.into(), timestamp: None, id: None }
    }

    #[test]
    fn a_run_gives_up_early_only_on_writers_it_cannot_catch_up_with() {
        assert_eq!((pass_limit(12, 32), pass_limit(32, 32), pass_limit(33, 32), pass_limit(1, 0)), (100, 100, 10, 100));
    }

    #[test]
    fn recovers_the_user_text_of_a_round_exactly() {
        let user = "I moved to Lisbon last spring.\nThe rent is lower: about half.";
        let rounds = build_rounds(&[msg("user", user), msg("assistant", "Nice!\nuser: not a real turn"), msg("tool", "ok")], 1200);
        let r = &rounds[0];
        let focus = r.focus.clone().unwrap();
        for prefix in ["", "search_document: "] {
            let h = content_hash(&format!("{prefix}{focus}"));
            assert_eq!(recover_focus(&r.text, &h, &["passage: ", prefix]).as_deref(), Some(focus.as_str()));
        }
        assert_eq!(recover_focus(&r.text, "0000", &[""]), None);
        assert_eq!(recover_focus("no role prefix", "0000", &[""]), None);
    }
}

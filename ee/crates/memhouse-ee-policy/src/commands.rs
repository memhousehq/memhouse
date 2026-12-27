// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! The commands on policy layers (POL-06): validate, propose, approve, roll back, compare, and the
//! reports of what is active, what conflicts and what a caller runs. The tenant-wide policy is
//! stored, approved and rolled back by the open source engine's own commands; these add what a
//! layer changes: the comparison with the layers above and below it.
//!
//! **What a check depends on.** A command's check reads the active layers once and holds its
//! commit to them, each by its last activation. Who is in which team is not part of that read where
//! it can be avoided: the tenant's policy is compared with every lower layer directly, a team's
//! with every agent's layer (an override for an agent outside the team is `potential`). Only a
//! command in an agent's own layer depends on the agent's team, which its commit reads again
//! ([`LayerCheck::member`]).

use crate::dry_run::PolicyDryRunSummary;
use crate::merge::*;
use crate::runtime::{chain, find, layers_now, org_of, principal_team, ActiveLayers};
use crate::spec::{selector, Layer, LayerSpec};
use memhouse_core::policy::*;
use memhouse_core::template_install::PolicyBase;
use memhouse_core::{error, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Whether a spec compiles in its layer, and what it sets differently from the other layers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayerValidation {
    pub valid: bool,
    /// What the layer's callers would run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compiled: Option<CompiledPolicy>,
    pub violations: Vec<Violation>,
    /// Where the spec and another layer set one field differently, with the rule that decides
    /// and the layer that wins. A `refused` entry is also a violation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<PolicyConflict>,
}

/// A stored version, with the conflicts between it and the layers as they are active now.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayerVersion {
    #[serde(flatten)]
    pub record: PolicySpecRecord,
    /// `org`, `team:<id>` or `agent:<id>`.
    pub layer: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<PolicyConflict>,
    /// The newest dry run of this spec, if it has one: its window and totals (POL-05).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<PolicyDryRunSummary>,
    /// The dry runs could not be read (the log says why): none shown here does not mean none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_runs_unread: bool,
}

/// A layer's policy: what runs for its callers, its versions and its activations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayeredStatus {
    /// `org`, `team:<id>` or `agent:<id>`.
    pub layer: String,
    #[serde(flatten)]
    pub status: PolicyStatus,
    /// With the tenant's policy: its team and agent layers that have an active version.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<LayerStatus>,
    /// The newest dry run of each version that has one, by version.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dry_runs: BTreeMap<u32, PolicyDryRunSummary>,
    /// The dry runs could not be read (the log says why): none shown here does not mean none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_runs_unread: bool,
}

/// Two policies of one layer to compare.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerDiffRequest {
    /// `default` (the layer removed) or a version (`3`, `v3`); absent: what runs now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// `default` or a version; give this or `spec`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// A spec to compare, compiled but not stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<LayerSpec>,
    /// Compare within a team's layer. Without `team` and `agent`: the layer of the spec or of the
    /// `to` version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// Compare within an agent's layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

/// What a layer's callers run under without the layer, with what was read to say so.
pub(crate) struct Inherited {
    pub policy: CompiledPolicy,
    /// As [`LayerCheck::layers`].
    pub layers: Vec<(String, PolicyBase)>,
    /// As [`LayerCheck::teams`].
    pub teams: Vec<(String, Option<String>)>,
}

/// A spec compiled for its layer, as the layers stand: everything here is from one read of
/// the tenant's active layers, so a command can hold its commit to that read (`layers`).
pub(crate) struct LayerCheck {
    /// What would run for the layer's callers (for the org layer: the tenant's policy).
    pub compiled: Option<CompiledPolicy>,
    pub violations: Vec<Violation>,
    /// Every pair of the spec's layer and another layer that declare a field differently.
    /// For a team's spec this includes, marked `potential`, what it would override in the
    /// layer of an agent that is not a member now.
    pub conflicts: Vec<PolicyConflict>,
    /// The last activation (id and version) of every active layer of the tenant as the check
    /// read them, by layer key (the empty key: the tenant-wide policy), in key order.
    pub layers: Vec<(String, PolicyBase)>,
    /// What runs for the layer's callers now, before the spec: the tenant's policy with the
    /// layer's active version (and, for an agent, its team's) merged over it. The regression
    /// gate's reference (QUAL-05). Absent when the spec does not compile on its own.
    pub running: Option<CompiledPolicy>,
    /// Every principal whose team the check read, with that team ([`team_id`]; none: no team, or
    /// no stored principal): the agent of an agent's layer, and for a team's layer the agent of
    /// every active one. The team decides which layer is above the agent's, and so what the
    /// approver is asked about: the commit is held to it (`PolicyCommit::if_teams`).
    pub teams: Vec<(String, Option<String>)>,
}

impl LayerCheck {
    /// A spec that does not compile on its own: nothing was read.
    pub(crate) fn failed(violations: Vec<Violation>) -> LayerCheck {
        LayerCheck { compiled: None, violations, conflicts: vec![], layers: vec![], running: None, teams: vec![] }
    }

    /// The settings of lower layers the spec makes void for callers that are under both
    /// layers now: what an approval needs the approver's word for (POL-06). An entry marked
    /// `potential` is not one of them.
    pub(crate) fn overridden(&self) -> Vec<PolicyConflict> {
        self.conflicts.iter().filter(|c| c.rule == ConflictRule::Overridden && !c.potential).cloned().collect()
    }
}

fn dedup(conflicts: &mut Vec<PolicyConflict>) {
    let mut seen = std::collections::HashSet::new();
    conflicts.retain(|c| seen.insert((c.path.clone(), c.upper.clone(), c.lower.clone())));
    conflicts.sort_by(|a, b| (&a.lower, &a.upper, &a.path).cmp(&(&b.lower, &b.upper, &b.path)));
}

/// A stored spec with its layer.
fn stored(rec: &PolicySpecRecord) -> anyhow::Result<LayerSpec> {
    serde_json::from_value(rec.spec.clone()).map_err(|e| error::invalid(format!("stored spec v{} can't be read: {e}", rec.version)))
}

/// The error of comparing, within one layer, a policy that is of another.
fn other_layer(what: &str, of: &Layer, within: &Layer) -> anyhow::Error {
    error::invalid(format!(
        "{what} is of the {} layer and the comparison is within the {} layer: compare versions of one layer (`default` is that layer removed), or leave out the team or agent to compare within the policy's own layer",
        of.label(),
        within.label()
    ))
}

pub(crate) fn plural(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// The layer commands on an engine.
#[derive(Clone, Copy)]
pub struct Layers<'e> {
    pub(crate) engine: &'e Engine,
}

/// Where a proposed spec came from, when it was drafted (POL-02).
pub(crate) struct Origin {
    /// For the proposal's audit event.
    pub detail: Value,
    /// The layer's active version that the draft changes.
    pub base: Option<u32>,
}

impl<'e> Layers<'e> {
    pub fn of(engine: &'e Engine) -> Layers<'e> {
        Layers { engine }
    }

    /// Compile a spec for its layer as the layers stand now, without storing anything: what would
    /// run, every violation, and every conflict with another layer.
    pub async fn validate(&self, tenant: &str, spec: &LayerSpec) -> anyhow::Result<LayerValidation> {
        let c = self.layer_check(tenant, spec, None).await?;
        let valid = c.violations.is_empty();
        Ok(LayerValidation { valid, compiled: c.compiled.filter(|_| valid), violations: c.violations, conflicts: c.conflicts })
    }

    /// Audit and count a refused change of a layer, with the violations and conflicts found.
    pub(crate) async fn refused(&self, tenant: &str, by: &str, version: Option<u32>, reason: &str, layer: &Layer, (violations, conflicts): (&[Violation], &[PolicyConflict])) {
        let mut more = json!({ "layer": layer.label() });
        if !conflicts.is_empty() {
            more["conflicts"] = audit_conflicts(conflicts);
        }
        self.engine.policy_refused_with(tenant, by, version, reason, violations, more).await
    }

    /// Store a spec as the tenant's next version, if it compiles in its layer. It runs only once
    /// approved. The conflicts with other layers found now are named in its audit event.
    pub async fn propose(&self, tenant: &str, spec: &LayerSpec, by: &str, note: Option<&str>) -> anyhow::Result<LayerVersion> {
        let check = self.layer_check(tenant, spec, None).await?;
        self.propose_checked(tenant, spec, by, note, None, check).await
    }

    /// [`Layers::propose`] with the check of the spec already made, and with where the spec came
    /// from for the audit event: a spec drafted from plain language says so (`drafted_from`,
    /// POL-02), and is stored only while the version it changes is active. What such a proposal
    /// says of its loosenings is of the read of the layers that validates it.
    pub(crate) async fn propose_checked(
        &self,
        tenant: &str,
        spec: &LayerSpec,
        by: &str,
        note: Option<&str>,
        origin: Option<Origin>,
        check: LayerCheck,
    ) -> anyhow::Result<LayerVersion> {
        let layer = spec.layer();
        if !check.violations.is_empty() {
            self.refused(tenant, by, None, "does_not_compile", &layer, (&check.violations, &check.conflicts)).await;
            return Err(violations_error(&check.violations));
        }
        let (value, hash) = (serde_json::to_value(spec)?, spec.hash());
        let note = note.map(str::trim).filter(|n| !n.is_empty());
        // The store numbers the version and writes it into the event, in one transaction.
        let mut detail = json!({ "version": null, "name": spec.spec.name, "spec_hash": hash, "layer": layer.label() });
        if !check.conflicts.is_empty() {
            detail["conflicts"] = audit_conflicts(&check.conflicts);
        }
        let if_active = origin.as_ref().map(|o| (layer.key(), o.base));
        if let Some(o) = origin {
            detail["drafted_from"] = o.detail;
        }
        let proposal = PolicyProposal {
            tenant: tenant.to_string(),
            name: spec.spec.name.clone(),
            spec: value,
            spec_hash: hash,
            by: by.to_string(),
            note: note.map(str::to_string),
            if_active,
            audit: vec![policy_event(by, "policy.propose", detail)],
        };
        let record = self.engine.policy_source.propose(&proposal).await?;
        // The proposal is stored, and its dry run only informs: a failed read of the audit log
        // does not make the proposal a failed request, whose retry would store it twice.
        let (mut dry_runs, dry_runs_unread) = self.dry_runs_shown(tenant, std::slice::from_ref(&record)).await;
        let dry_run = dry_runs.remove(&record.spec_hash);
        Ok(LayerVersion { record, layer: layer.label(), conflicts: check.conflicts, dry_run, dry_runs_unread })
    }

    async fn record(&self, tenant: &str, version: u32) -> anyhow::Result<PolicySpecRecord> {
        self.engine.policy_source.spec(tenant, version).await?.ok_or_else(|| error::not_found(format!("policy v{version} not found")))
    }

    /// A stored version and its conflicts with the layers as they are active now: what an approver
    /// reads. For a version that is active itself, that is with the layers around it.
    pub async fn version(&self, tenant: &str, version: u32) -> anyhow::Result<LayerVersion> {
        let record = self.record(tenant, version).await?;
        let spec = stored(&record)?;
        let check = self.layer_check(tenant, &spec, Some(version)).await?;
        let (mut dry_runs, dry_runs_unread) = self.dry_runs_shown(tenant, std::slice::from_ref(&record)).await;
        let dry_run = dry_runs.remove(&record.spec_hash);
        Ok(LayerVersion { layer: spec.layer().label(), record, conflicts: check.conflicts, dry_run, dry_runs_unread })
    }

    /// Approve a proposed version and activate it in its layer. `accept_conflicts`: the approver
    /// accepts that the version makes settings of layers under it void; without that, such a
    /// version is not approved.
    pub async fn approve(&self, tenant: &str, version: u32, approver: &str, accept_conflicts: bool) -> anyhow::Result<CompiledPolicy> {
        let approver = approver_name(approver)?;
        let rec = self.record(tenant, version).await?;
        let layer = Layer::of_stored(&rec.spec);
        if layer == Layer::Org {
            // The engine's own approval, which asks `LayeredPolicies::check_under`.
            return self.engine.policy_approve_with(tenant, version, approver, accept_conflicts).await;
        }
        if rec.status == SpecStatus::Approved {
            return Err(error::conflict(format!("policy v{version} is already approved; activate it again with a rollback to v{version}")));
        }
        let spec = stored(&rec)?;
        // The layer's last activation, read before the check: what the approval is written
        // over. An activation in this layer after this read refuses the commit.
        let last = PolicyBase::of(self.engine.policy_source.history_in(tenant, &layer.key(), 1).await?.first());
        // Compiled again now: under the governance in force, and against the layers as they are
        // active at this moment, which may not be what they were when it was proposed.
        let check = self.layer_check(tenant, &spec, Some(version)).await?;
        let overridden = check.overridden();
        let (compiled, running) = match (check.compiled, check.running) {
            (Some(c), Some(r)) if check.violations.is_empty() => (c, r),
            _ => {
                self.refused(tenant, approver, Some(version), "does_not_compile", &layer, (&check.violations, &check.conflicts)).await;
                return Err(violations_error(&check.violations));
            }
        };
        // A version that makes settings of lower layers void is approved only by someone who was
        // shown them and said so. The stricter value wins either way. That is asked for the
        // callers under both layers now; what a team's version would override in the layer of an
        // agent that is not a member (`potential`) is recorded with the approval below, in
        // `conflicts`, and needs no acknowledgement.
        if !overridden.is_empty() && !accept_conflicts {
            self.refused(tenant, approver, Some(version), "overrides_lower_layers", &layer, (&[], &overridden)).await;
            let lines: Vec<String> = overridden.iter().map(|c| c.to_string()).collect();
            return Err(error::conflict(format!(
                "policy v{version} is not approved: {}\nChange those layers, or approve with `--accept-conflicts` (`accept_conflicts=true`): the stricter value of the {} layer then wins and they are shown as overridden",
                overrides_text(&lines),
                layer.label()
            )));
        }
        if let Some(u) = self.dry_run_unmet(tenant, &rec.spec_hash).await? {
            self.refused(tenant, approver, Some(version), u.reason, &layer, (&[], &[])).await;
            return Err(error::conflict(format!("policy v{version} is not approved: {}", u.why)));
        }
        // Recorded before a replay can stamp a record with either version (GOV-03).
        self.engine.store.policy_put(&compiled.line()).await?;
        self.engine.store.policy_put(&running.line()).await?;
        let mut audit = vec![];
        // QUAL-05: a policy that degrades the tenant's suites is not promoted. The candidate is
        // compared with what runs now for the same callers: the tenant's policy with the layer's
        // active version merged over it, not the tenant's policy alone, which the layer may have
        // improved on. The commit holds the tenant to that read, and to the suites replayed.
        // The commit marks the replays passed; being of a merged policy they are still no reference
        // for a gate of the tenant's policy or of the engine (`eval_reference`).
        let mut gate = None;
        if self.engine.cfg.eval.gate {
            let suites = self.engine.store.eval_suites(tenant).await?;
            gate = Some(GateInputs { suites: suites.iter().map(|s| (s.name.clone(), s.hash.clone())).collect(), compared_with: None, replays: vec![] });
            if let Some((report, replays)) = self.engine.eval_gate_between(tenant, Arc::new(running), Arc::new(compiled.clone()), &suites).await? {
                let detail = json!({ "version": version, "layer": layer.label(), "compiled": compiled.version, "against": report.before_policy, "passed": report.passed, "findings": report.findings });
                if !report.passed {
                    let refusal = json!({ "version": version, "reason": "regression_gate", "gate": detail });
                    self.engine.store.audit(approver, "policy.refuse", tenant, None, None, refusal).await?;
                    return Err(error::conflict(format!("policy v{version} is not approved: {}", report.text(false))));
                }
                audit.push(policy_event(approver, "policy.gate", detail));
                if let Some(g) = &mut gate {
                    g.replays = replays;
                }
            }
        }
        let mut detail = json!({ "version": version, "compiled": compiled.version, "proposed_by": rec.proposed_by, "layer": layer.label() });
        if !check.conflicts.is_empty() {
            detail["conflicts"] = audit_conflicts(&check.conflicts);
        }
        if !overridden.is_empty() {
            detail["accepted_conflicts"] = audit_conflicts(&overridden);
        }
        audit.push(policy_event(approver, "policy.approve", detail));
        // The approval, the activation and their audit events, or nothing: written only while the
        // layers are what the check above read, each by the activation it was read under, this layer's
        // activation is the one the gate compared with, and every agent the check asked the team of is
        // still in that team. If any changed, the approver runs the
        // command again.
        let commit = PolicyCommit {
            gate,
            if_last: Some(last),
            if_layers: Some(check.layers),
            if_teams: check.teams,
            audit,
            ..PolicyCommit::new(tenant, &layer.key(), LayerChange::Approve { version }, approver, &compiled.version)
        };
        let done = self.engine.policy_source.commit(&commit).await;
        // Whatever the answer, this process reads the layers again.
        self.engine.policy_activated(tenant);
        match done {
            Ok(true) => Ok(compiled),
            Ok(false) => Err(error::conflict(format!("policy v{version} was approved meanwhile"))),
            Err(e) if error::coded(&e) == Some(error::ErrorCode::Conflict) => Err(error::conflict(format!("policy v{version} is not approved: {e:#}"))),
            Err(e) => Err(e),
        }
    }

    /// Activate an earlier policy of a layer: `to`, or the one active before the current one. For
    /// a team or an agent, `default` leaves it without a layer, and a version is activated only
    /// if it still tightens the layers above it as they are now.
    pub async fn rollback(&self, tenant: &str, layer: &Layer, to: Option<PolicyTarget>, by: &str) -> anyhow::Result<CompiledPolicy> {
        if *layer == Layer::Org {
            return self.engine.policy_rollback(tenant, to, by).await;
        }
        let history = self.engine.policy_source.history_in(tenant, &layer.key(), 1000).await?;
        // What the rollback goes back from: the commit is written only over this activation.
        let last = PolicyBase::of(history.first());
        let current = last.and_then(|b| b.version);
        let target = match to {
            Some(t) => t,
            None => match history.iter().skip(1).find(|a| a.version != current) {
                Some(a) => PolicyTarget::of(a.version),
                None if current.is_some() => PolicyTarget::Default,
                None => return Err(error::invalid("there is no earlier policy to roll back to")),
            },
        };
        let (compiled, conflicts, read, teams) = match target {
            // What the layer's callers run under without it: the layers above, as read here. The
            // commit is held to that read, so the policy answered and audited is the one that runs
            // once it is written.
            PolicyTarget::Default => {
                let i = self.layer_without(tenant, layer).await?;
                (i.policy, vec![], i.layers, i.teams)
            }
            PolicyTarget::Version(n) => {
                let rec = self
                    .engine
                    .policy_source
                    .spec(tenant, n)
                    .await?
                    .filter(|r| Layer::of_stored(&r.spec) == *layer)
                    .ok_or_else(|| error::not_found(format!("policy v{n} not found in the {} layer", layer.label())))?;
                if rec.status != SpecStatus::Approved {
                    self.refused(tenant, by, Some(n), "not_approved", layer, (&[], &[])).await;
                    return Err(error::forbidden(format!("policy v{n} is not approved, and only approved policies execute (POL-03); approve it first")));
                }
                let check = self.layer_check(tenant, &stored(&rec)?, Some(n)).await?;
                match check.compiled {
                    Some(c) if check.violations.is_empty() => (c, check.conflicts, check.layers, check.teams),
                    _ => {
                        self.refused(tenant, by, Some(n), "does_not_compile", layer, (&check.violations, &check.conflicts)).await;
                        return Err(error::invalid(format!(
                            "policy v{n} no longer compiles under the current governance and the layers above it: {:#}",
                            violations_error(&check.violations)
                        )));
                    }
                }
            }
        };
        self.engine.store.policy_put(&compiled.line()).await?;
        let mut detail = json!({ "from": current, "to": target.version(), "compiled": compiled.version, "layer": layer.label() });
        // A rollback is not held up by what it overrides below it: the stricter value wins, and
        // the audit event says which settings of lower layers that makes void. (Entries marked
        // `potential` are of agents outside the team; they are recorded too.)
        let overridden: Vec<PolicyConflict> = conflicts.into_iter().filter(|c| c.rule == ConflictRule::Overridden).collect();
        if !overridden.is_empty() {
            detail["overridden"] = audit_conflicts(&overridden);
        }
        // Only over the activation this command read as the layer's current one: a second rollback
        // prepared from the same state is refused and told what is active now.
        let change = LayerChange::Activate { version: target.version(), action: "rollback".into() };
        let commit = PolicyCommit {
            if_last: Some(last),
            if_layers: Some(read),
            if_teams: teams,
            audit: vec![policy_event(by, "policy.rollback", detail)],
            ..PolicyCommit::new(tenant, &layer.key(), change, by, &compiled.version)
        };
        let done = self.engine.policy_source.commit(&commit).await;
        self.engine.policy_activated(tenant);
        done?;
        Ok(compiled)
    }

    /// A version, or `default`, within a layer: for a team or an agent, `default` is the layer
    /// removed (what its callers run under without it), not the configuration. A version of
    /// another layer is an invalid request that names both layers.
    async fn resolve_in(&self, tenant: &str, layer: &Layer, target: PolicyTarget) -> anyhow::Result<CompiledPolicy> {
        match target {
            PolicyTarget::Default if *layer != Layer::Org => Ok(self.layer_without(tenant, layer).await?.policy),
            PolicyTarget::Default => self.engine.policy_resolve(tenant, target).await,
            PolicyTarget::Version(n) => {
                let rec = self.record(tenant, n).await?;
                let of = Layer::of_stored(&rec.spec);
                if of != *layer {
                    return Err(other_layer(&format!("policy v{n}"), &of, layer));
                }
                if of == Layer::Org {
                    return self.engine.policy_resolve(tenant, target).await;
                }
                self.layer_compiled(tenant, &stored(&rec)?, Some(n)).await
            }
        }
    }

    /// The changed settings between two policies of one layer, each compiled under the governance
    /// and the other layers in force now.
    pub async fn diff(&self, tenant: &str, req: &LayerDiffRequest) -> anyhow::Result<PolicyDiff> {
        let to_target = req.to.as_deref().map(PolicyTarget::parse).transpose()?;
        // Without a selector the layer is the spec's or the `to` version's own.
        let layer = match Layer::new(req.team.as_deref(), req.agent.as_deref())? {
            Layer::Org => match (&req.spec, to_target) {
                (Some(s), _) => s.layer(),
                (None, Some(PolicyTarget::Version(n))) => Layer::of_stored(&self.record(tenant, n).await?.spec),
                _ => Layer::Org,
            },
            l => l,
        };
        let to = match (to_target, &req.spec) {
            (Some(t), None) => self.resolve_in(tenant, &layer, t).await?,
            (None, Some(s)) if s.layer() != layer => return Err(other_layer("the spec", &s.layer(), &layer)),
            (None, Some(s)) if layer == Layer::Org => s.compile(&self.engine.cfg, tenant, None).map_err(|v| violations_error(&v))?,
            (None, Some(s)) => self.layer_compiled(tenant, s, None).await?,
            _ => return Err(error::invalid("name exactly one of `to` and `spec`")),
        };
        let from = match &req.from {
            Some(f) => self.resolve_in(tenant, &layer, PolicyTarget::parse(f)?).await?,
            None => self.status(tenant, &layer).await?.status.running,
        };
        Ok(PolicyDiff { from: from.version, to: to.version, changes: diff(&from.policy, &to.policy) })
    }

    async fn dry_runs_by_version(&self, tenant: &str, specs: &[PolicySpecRecord]) -> (BTreeMap<u32, PolicyDryRunSummary>, bool) {
        let (found, unread) = self.dry_runs_shown(tenant, specs).await;
        (specs.iter().filter_map(|r| Some((r.version, found.get(&r.spec_hash)?.clone()))).collect(), unread)
    }

    /// What runs for a layer's callers, its versions and its activations; for the tenant's policy
    /// also the layers under it.
    pub async fn status(&self, tenant: &str, layer: &Layer) -> anyhow::Result<LayeredStatus> {
        if *layer == Layer::Org {
            let status = self.engine.policy_status(tenant).await?;
            let (dry_runs, dry_runs_unread) = self.dry_runs_by_version(tenant, &status.specs).await;
            return Ok(LayeredStatus { layer: layer.label(), status, layers: self.layer_statuses(tenant).await?, dry_runs, dry_runs_unread });
        }
        let history = self.engine.policy_source.history_in(tenant, &layer.key(), 50).await?;
        let active = history.first().and_then(|a| a.version);
        let specs: Vec<PolicySpecRecord> = self.engine.policy_source.specs(tenant).await?.into_iter().filter(|r| Layer::of_stored(&r.spec) == *layer).collect();
        let (running, warning) = self.layer_running(tenant, layer).await?;
        let (dry_runs, dry_runs_unread) = self.dry_runs_by_version(tenant, &specs).await;
        Ok(LayeredStatus {
            layer: layer.label(),
            status: PolicyStatus { tenant: tenant.to_string(), active, running, warning, specs, history },
            layers: vec![],
            dry_runs,
            dry_runs_unread,
        })
    }

    /// Compile a spec for its layer against the layers as they are active now (POL-06): what
    /// would run, the violations (a team or agent layer loosening a layer above it is one), and
    /// every conflict with a layer above or below it.
    pub(crate) async fn layer_check(&self, tenant: &str, spec: &LayerSpec, version: Option<u32>) -> anyhow::Result<LayerCheck> {
        let layer = spec.layer();
        let alone = match spec.compile(&self.engine.cfg, tenant, version) {
            Ok(c) => c,
            Err(v) => return Ok(LayerCheck::failed(v)),
        };
        let cfg = &self.engine.cfg;
        let ActiveLayers { layers: active, bases: layers } = layers_now(self.engine, tenant, None).await?;
        let org = org_of(&active);
        let me = Link { label: layer.label(), spec, version, mode: Mode::Candidate };
        let (mut conflicts, mut violations): (Vec<PolicyConflict>, Vec<Violation>) = (vec![], vec![]);
        let mut teams = vec![];
        let mut mine = |problems: &[Problem]| {
            for p in problems.iter().filter(|p| p.label == me.label) {
                violations.extend(p.violations.iter().cloned());
            }
        };
        let (compiled, running) = match &layer {
            Layer::Org => {
                // The candidate replaces the org layer, which is above every team's and every
                // agent's layer whoever is in which team: each active layer under it is
                // compared with it directly. An agent's layer is not looked at through its
                // team's (which may hide what the candidate overrides in it today and would
                // not after the agent changes teams), so the result does not depend on who
                // is in which team, and the layers' activations are all the check read.
                for a in active.iter().filter(|a| a.layer != Layer::Org) {
                    let label = a.layer.label();
                    let links = [a.link(Mode::Active)];
                    conflicts
                        .extend(effective(cfg, tenant, Some(Org { spec, version, kept: None }), &links).conflicts.into_iter().filter(|c| c.upper == "org" && c.lower == label));
                }
                (alone, chain(cfg, tenant, &active, None, None).policy)
            }
            Layer::Team(t) => {
                let eff = effective(cfg, tenant, org, std::slice::from_ref(&me));
                mine(&eff.problems);
                conflicts.extend(eff.conflicts);
                // Every agent's layer is, or may come to be, under the candidate: an agent can
                // be moved into the team later, with no policy command. What the candidate
                // overrides in a member's layer needs the approver's word; what it would
                // override in another agent's layer is reported and recorded as `potential`.
                for a in &active {
                    let Layer::Agent(id) = &a.layer else { continue };
                    let team = principal_team(self.engine, tenant, id).await?;
                    let member = team.as_deref() == Some(t.as_str());
                    teams.push((id.clone(), team));
                    let label = a.layer.label();
                    let links = [Link { mode: Mode::Active, ..me.clone() }, a.link(Mode::Active)];
                    for mut c in effective(cfg, tenant, org, &links).conflicts.into_iter().filter(|c| (c.upper == me.label || c.upper == COMBINED) && c.lower == label) {
                        if !member {
                            if c.rule != ConflictRule::Overridden {
                                continue;
                            }
                            c.potential = true;
                            c.reason.push_str(&format!("; {id} is not in the team now: this applies if it is or becomes a member"));
                        }
                        conflicts.push(c);
                    }
                }
                (eff.policy, chain(cfg, tenant, &active, Some(t), None).policy)
            }
            Layer::Agent(id) => {
                let team = principal_team(self.engine, tenant, id).await?;
                teams.push((id.clone(), team.clone()));
                let over = team.as_ref().and_then(|t| find(&active, &Layer::Team(t.clone())));
                let links: Vec<Link<'_>> = over.map(|t| t.link(Mode::Active)).into_iter().chain([me.clone()]).collect();
                let eff = effective(cfg, tenant, org, &links);
                mine(&eff.problems);
                // Against every layer above it: the tenant's policy and its team's.
                conflicts.extend(eff.conflicts.into_iter().filter(|c| c.lower == me.label));
                (eff.policy, chain(cfg, tenant, &active, team.as_deref(), Some(id)).policy)
            }
        };
        dedup(&mut conflicts);
        for c in conflicts.iter().filter(|c| c.rule == ConflictRule::Refused) {
            let above = if c.upper == COMBINED { "the layers above it combine into".to_string() } else { format!("the {} layer sets", c.upper) };
            violations.push(Violation {
                path: c.path.clone(),
                rule: "PR-1".into(),
                message: format!(
                    "{} would loosen what {above} ({}); a team or agent layer may only make the layers above it stricter (PR-1, POL-06)",
                    c.lower_value, c.upper_value
                ),
            });
        }
        let mut seen = std::collections::HashSet::new();
        violations.retain(|v| seen.insert((v.path.clone(), v.message.clone())));
        Ok(LayerCheck { compiled: Some(compiled), violations, conflicts, layers, running: Some(running), teams })
    }

    /// A team's or agent's spec compiled over the layers above it, or its violations as an error.
    async fn layer_compiled(&self, tenant: &str, spec: &LayerSpec, version: Option<u32>) -> anyhow::Result<CompiledPolicy> {
        let check = self.layer_check(tenant, spec, version).await?;
        match check.compiled {
            Some(c) if check.violations.is_empty() => Ok(c),
            _ => Err(violations_error(&check.violations)),
        }
    }

    /// What a layer's callers run under while the layer itself has no policy, and the
    /// last activation of every layer as this read found them ([`LayerCheck::layers`]): a
    /// command that answers with the policy holds its commit to them.
    async fn layer_without(&self, tenant: &str, layer: &Layer) -> anyhow::Result<Inherited> {
        let active = layers_now(self.engine, tenant, Some(layer)).await?;
        let (team, teams) = match layer {
            Layer::Agent(id) => {
                let team = principal_team(self.engine, tenant, id).await?;
                (team.clone(), vec![(id.clone(), team)])
            }
            // A team's callers without its layer run the tenant's policy (and each its own
            // layer, which is not this layer's).
            _ => (None, vec![]),
        };
        Ok(Inherited { policy: chain(&self.engine.cfg, tenant, &active.layers, team.as_deref(), None).policy, layers: active.bases, teams })
    }

    /// What a team's or agent's callers run under now, and a warning when the layer is not
    /// applied as written.
    pub(crate) async fn layer_running(&self, tenant: &str, layer: &Layer) -> anyhow::Result<(CompiledPolicy, Option<String>)> {
        let active = layers_now(self.engine, tenant, None).await?;
        let (team, agent) = match layer {
            Layer::Org => (None, None),
            Layer::Team(t) => (Some(t.clone()), None),
            Layer::Agent(id) => (principal_team(self.engine, tenant, id).await?, Some(id.clone())),
        };
        let eff = chain(&self.engine.cfg, tenant, &active.layers, team.as_deref(), agent.as_deref());
        let label = layer.label();
        let mut warnings: Vec<String> = eff.problems.iter().filter(|p| p.label == label).map(Problem::text).collect();
        let mut overridden: Vec<&str> = eff.conflicts.iter().filter(|c| c.lower == label && c.rule == ConflictRule::Overridden).map(|c| c.path.as_str()).collect();
        overridden.dedup();
        if !overridden.is_empty() {
            warnings.push(format!(
                "a stricter layer above overrides {} of this layer ({}); see `memhouse-ee layers conflicts`",
                plural(overridden.len(), "setting"),
                overridden.join(", ")
            ));
        }
        Ok((eff.policy, (!warnings.is_empty()).then(|| warnings.join("; "))))
    }

    /// The tenant's team and agent layers that have an active version, in label order.
    async fn layer_statuses(&self, tenant: &str) -> anyhow::Result<Vec<LayerStatus>> {
        let active = layers_now(self.engine, tenant, None).await?;
        let mut out = vec![];
        for a in active.layers.iter().filter(|a| a.layer != Layer::Org) {
            let (team, agent) = match &a.layer {
                Layer::Agent(id) => (principal_team(self.engine, tenant, id).await?, Some(id.clone())),
                Layer::Team(t) => (Some(t.clone()), None),
                Layer::Org => (None, None),
            };
            let eff = chain(&self.engine.cfg, tenant, &active.layers, team.as_deref(), agent.as_deref());
            let label = a.layer.label();
            let problems: Vec<String> = eff.problems.iter().filter(|p| p.label == label).map(Problem::text).collect();
            out.push(LayerStatus {
                overridden: eff.conflicts.into_iter().filter(|c| c.lower == label && c.rule == ConflictRule::Overridden).collect(),
                warning: (!problems.is_empty()).then(|| problems.join("; ")),
                layer: label,
                version: a.rec.version,
                name: a.rec.name.clone(),
            });
        }
        out.sort_by(|a, b| a.layer.cmp(&b.layer));
        Ok(out)
    }

    /// Every pair of the tenant's active layers that declare a field differently, each with
    /// the rule that decides it and the layer whose value runs for the callers of the pair's
    /// lower layer (POL-06): a layer against every layer above it, not only the one the
    /// value above it came from. An agent's layer is paired with its team's as the agent's
    /// principal stands now. With `layer`, the pairs that layer is part of.
    pub async fn conflicts(&self, tenant: &str, layer: Option<&Layer>) -> anyhow::Result<PolicyConflictReport> {
        let active = layers_now(self.engine, tenant, None).await?;
        let (mut conflicts, mut warnings) = (vec![], vec![]);
        for a in active.layers.iter().filter(|a| a.layer != Layer::Org) {
            let (team, agent) = match &a.layer {
                Layer::Agent(id) => (principal_team(self.engine, tenant, id).await?, Some(id.clone())),
                Layer::Team(t) => (Some(t.clone()), None),
                Layer::Org => (None, None),
            };
            let eff = chain(&self.engine.cfg, tenant, &active.layers, team.as_deref(), agent.as_deref());
            // Every pair of layers that declare a field differently, each from the merge of
            // its lower layer's callers: the tenant's policy against a team's as it stands
            // for the team (an agent of the team may tune the field again, which is that
            // agent's pair), any layer against an agent's as it stands for the agent.
            let label = a.layer.label();
            conflicts.extend(eff.conflicts.into_iter().filter(|c| c.lower == label));
            warnings.extend(eff.problems.iter().map(Problem::text));
        }
        dedup(&mut conflicts);
        warnings.sort();
        warnings.dedup();
        if let Some(l) = layer {
            let label = l.label();
            conflicts.retain(|c| c.upper == label || c.lower == label);
        }
        Ok(PolicyConflictReport { tenant: tenant.to_string(), conflicts, warnings })
    }

    /// The policy a caller in `team` with the id `agent` runs under, read from the store now,
    /// with the layer each setting comes from and the conflicts between the layers merged.
    pub async fn effective(&self, tenant: &str, team: Option<&str>, agent: Option<&str>) -> anyhow::Result<PolicyEffective> {
        let (team, agent) = (selector("team", team)?, selector("agent", agent)?);
        self.effective_of(tenant, team, agent).await
    }

    /// [`Layers::effective`] for a team and an agent already in their one form.
    async fn effective_of(&self, tenant: &str, team: Option<&str>, agent: Option<&str>) -> anyhow::Result<PolicyEffective> {
        let active = layers_now(self.engine, tenant, None).await?;
        let eff = chain(&self.engine.cfg, tenant, &active.layers, team, agent);
        let mut body = plain(&eff.policy.policy);
        if let Some(o) = body.as_object_mut() {
            for k in ["tenant", "spec", "layers", "decisions"] {
                o.remove(k);
            }
        }
        let mut leaves = BTreeMap::new();
        flatten("", &body, &mut leaves);
        // A compiled body leaves this one out at 0; a layer may be what set it to 0.
        leaves.entry("ranking.list_extra".into()).or_insert_with(|| json!(0));
        let fields = leaves.into_iter().map(|(path, value)| EffectiveField { layer: eff.origins.get(&path).cloned().unwrap_or_else(|| "config".into()), path, value }).collect();
        let mut conflicts = eff.conflicts;
        dedup(&mut conflicts);
        Ok(PolicyEffective {
            tenant: tenant.to_string(),
            team: team.map(str::to_string),
            agent: agent.map(str::to_string),
            policy: eff.policy,
            fields,
            conflicts,
            warnings: eff.problems.iter().map(Problem::text).collect(),
        })
    }

    /// [`Layers::effective`] for a principal: its team's layer and its own.
    pub async fn effective_principal(&self, tenant: &str, id: &str) -> anyhow::Result<PolicyEffective> {
        let p = self.engine.store.principal_get(id).await?.filter(|p| p.tenant == tenant).ok_or_else(|| error::not_found(format!("principal {id} not found")))?;
        // The stored team in the form the caller's own requests are resolved with
        // ([`team_id`]), not as a request's selector: the report is of what the principal runs
        // under.
        self.effective_of(tenant, team_id(p.team.as_deref()), Some(id)).await
    }
}

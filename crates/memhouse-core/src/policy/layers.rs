// SPDX-License-Identifier: Apache-2.0
//! What the engine knows of policy layers (POL-06): how they are stored, and the seam
//! ([`PolicyLayers`]) for the component that merges them.
//!
//! A tenant's policy can have layers under it, one for a team and one for an agent. Every
//! activation is of one layer, named by its key: empty for the tenant-wide policy, which is all
//! this engine runs by itself, `team:<id>` and `agent:<id>` for the others.
//!
//! An engine without a [`PolicyLayers`] can't say what a tenant's layers require, so it refuses
//! the requests of a tenant that has one active ([`Engine::policy_for_actor`]) instead of running
//! them under the tenant's policy alone, which may allow what a layer forbids. The operator can
//! turn the layers off ([`Engine::policy_drop_layers`]).

use super::*;
use crate::identity::Principal;
use crate::template_install::PolicyBase;

/// The key of the layer a stored spec is for, from its `scope`: empty for the tenant-wide policy.
pub fn layer_key_of(spec: &Value) -> String {
    let id = |k: &str| spec.get("scope").and_then(|s| s.get(k)).and_then(Value::as_str);
    match (id("team"), id("agent")) {
        (_, Some(a)) => format!("agent:{a}"),
        (Some(t), None) => format!("team:{t}"),
        (None, None) => String::new(),
    }
}

/// A principal's team in its one form: trimmed, and none when nothing is left. A team is stored
/// as given, because records are matched with it exactly; where it names a policy layer it is
/// compared in this form everywhere.
pub fn team_id(team: Option<&str>) -> Option<&str> {
    team.map(str::trim).filter(|t| !t.is_empty())
}

/// Whether a principal's team, as a store reads it inside a commit, is the one a command read
/// ([`PolicyCommit::if_teams`]).
pub fn team_is(stored: Option<&str>, expected: Option<&str>) -> bool {
    team_id(stored) == team_id(expected)
}

/// A principal's team as a command read it: `team` is `None` for an id that was no principal of
/// the tenant ([`crate::Store::principal_put_if`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldTeam {
    pub principal: String,
    pub team: Option<Option<String>>,
}

impl HeldTeam {
    /// Whether it is still so, for the row of the principal as the store reads it now.
    pub fn holds(&self, stored: Option<Option<&str>>) -> bool {
        match (&self.team, stored) {
            (None, None) => true,
            (Some(then), Some(now)) => team_is(now, then.as_deref()),
            _ => false,
        }
    }
}

/// How the version of a policy merged from several layers starts (`layers-<hash>`): what tells a
/// replay under such a policy from one under the tenant-wide policy.
pub const LAYERED_PREFIX: &str = "layers-";

/// A spec to store as a tenant's next version, `proposed`, with the audit events of the
/// proposal: one store transaction ([`crate::Store::policy_propose_commit`]).
#[derive(Debug, Clone)]
pub struct PolicyProposal {
    pub tenant: String,
    pub name: String,
    pub spec: Value,
    pub spec_hash: String,
    pub by: String,
    pub note: Option<String>,
    /// The key of a layer (empty: the tenant-wide policy) and the version that must still be active
    /// in it (`None`: none), for a spec made from that version: read under the tenant's lock, and
    /// a conflict with nothing written where another one is ([`activation_changed`]).
    pub if_active: Option<(String, Option<u32>)>,
    /// The version gets its number inside the transaction, so the store writes each event with
    /// that number as `version` in its detail ([`PolicyProposal::audit_for`]).
    pub audit: Vec<crate::intake::AuditEntry>,
}

impl PolicyProposal {
    /// The audit events as written for the version the store gave the number `version`.
    pub fn audit_for(&self, version: u32) -> Vec<crate::intake::AuditEntry> {
        let mut out = self.audit.clone();
        for a in out.iter_mut() {
            if let Some(o) = a.detail.as_object_mut() {
                o.insert("version".into(), json!(version));
            }
        }
        out
    }
}

/// What a policy command changes in one layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayerChange {
    /// Mark a `proposed` version approved and activate it.
    Approve { version: u32 },
    /// Activate an approved version again, or nothing (`None`: the default policy for the
    /// tenant-wide layer, no policy of its own for another), as `action` (`rollback`).
    Activate { version: Option<u32>, action: String },
}

/// An approval or a rollback with what the tenant must still be for it to be written and the
/// audit events it is written with: one store transaction ([`crate::Store::policy_commit`]).
///
/// Under the tenant's lock the store checks `gate`, `if_last`, `if_layers` and `if_teams`, then
/// that the version's spec is for `layer` ([`layer_key_of`]), then writes `change` and `audit`.
/// A condition that does not hold is a conflict that says what changed; a version of another
/// layer is an error. Whenever the result is an error, or `false`, nothing was written.
#[derive(Debug, Clone)]
pub struct PolicyCommit {
    pub tenant: String,
    /// The key of the layer the change is in (empty: the tenant-wide policy).
    pub layer: String,
    pub change: LayerChange,
    /// The approver, or who rolls back.
    pub by: String,
    /// The compiled policy version records are stamped with from then on.
    pub compiled: String,
    /// What the regression gate of an approval read ([`GateInputs`]).
    pub gate: Option<GateInputs>,
    /// When set: the last activation of `layer` as the command read it (`Some(None)`: it had
    /// none). Both its id and its version must still be the layer's last.
    pub if_last: Option<Option<PolicyBase>>,
    /// When set: the last activation of every layer of the tenant that has a version active, the
    /// tenant-wide one included, exactly. An activation, not only a version: a layer that was
    /// left and activated again meanwhile is not the layer the command read.
    pub if_layers: Option<Vec<(String, PolicyBase)>>,
    /// Principals of the tenant, each with its team as the command read it (`None`: no team, or
    /// no such principal). The store reads them again inside the transaction ([`team_is`]).
    pub if_teams: Vec<(String, Option<String>)>,
    /// The audit events of the command, in order.
    pub audit: Vec<crate::intake::AuditEntry>,
}

impl PolicyCommit {
    /// `change` in the layer `layer`, with no condition and no audit event.
    pub fn new(tenant: &str, layer: &str, change: LayerChange, by: &str, compiled: &str) -> PolicyCommit {
        PolicyCommit {
            tenant: tenant.into(),
            layer: layer.into(),
            change,
            by: by.into(),
            compiled: compiled.into(),
            gate: None,
            if_last: None,
            if_layers: None,
            if_teams: vec![],
            audit: vec![],
        }
    }
}

/// An audit event of a policy command, written in the command's own transaction.
pub fn policy_event(actor: &str, action: &str, detail: Value) -> crate::intake::AuditEntry {
    crate::intake::AuditEntry { actor: actor.to_string(), action: action.to_string(), subject: None, memory_id: None, detail }
}

/// A layer as an error names it, from its key.
fn layer_named(key: &str) -> &str {
    if key.is_empty() {
        "tenant-wide"
    } else {
        key
    }
}

/// The conflict of a [`PolicyCommit`] whose `if_layers` does not hold.
pub fn layers_changed() -> anyhow::Error {
    error::conflict(
        "the tenant's active policy layers changed since this command checked them (another policy was approved or rolled back meanwhile); nothing was changed by it: run the command again to check against the layers as they are now",
    )
}

/// The conflict of a [`PolicyCommit`] whose `if_teams` does not hold.
pub fn team_changed(principal: &str) -> anyhow::Error {
    error::conflict(format!(
        "the team of {principal} changed since this command checked it (the principal was updated meanwhile), so the layers above its own are not the ones the command compared with; nothing was changed by it: run the command again"
    ))
}

/// The conflict of a [`PolicyCommit`] whose `if_last` does not hold: `now` is the layer's last
/// activation as the store found it.
pub fn activation_changed(layer: &str, now: Option<PolicyBase>) -> anyhow::Error {
    let active = match now.and_then(|b| b.version) {
        Some(v) => format!("v{v} is active now"),
        None if layer.is_empty() => "the default policy is active now".to_string(),
        None => "it has no policy of its own now".to_string(),
    };
    error::conflict(format!(
        "the active policy of the {} layer changed while this command was prepared ({active}); nothing was changed by it: look at the policy's status and run the command again if it is still wanted",
        layer_named(layer)
    ))
}

/// The error of approving or activating a version in a layer its spec is not for.
pub fn wrong_layer(version: u32, spec_layer: &str, layer: &str) -> anyhow::Error {
    error::invalid(format!("policy v{version} is a spec of the {} layer and is not activated in the {} layer; nothing was changed", layer_named(spec_layer), layer_named(layer)))
}

/// Whether two readings of a tenant's active layers are of the same ones under the same
/// activations, in any order.
pub fn same_layers(a: &[(String, PolicyBase)], b: &[(String, PolicyBase)]) -> bool {
    a.len() == b.len() && a.iter().all(|x| b.contains(x))
}

/// What a tenant-wide policy means for the layers under it, from one read of them.
#[derive(Debug, Clone, Default)]
pub struct UnderCheck {
    /// The last activation of every active layer of the tenant, the tenant-wide one included.
    pub layers: Vec<(String, PolicyBase)>,
    /// The settings of those layers that the policy makes void, one line each.
    pub overridden: Vec<String>,
    /// The same, as an audit event keeps them.
    pub audit: Value,
    /// What an approver who is refused because of them can do.
    pub advice: String,
}

/// Why a policy may not be approved yet ([`PolicyLayers::unmet`]).
#[derive(Debug, Clone)]
pub struct Unmet {
    /// For the audit event and the metric, e.g. `no_dry_run`.
    pub reason: &'static str,
    /// For the approver: what is missing and how to get it.
    pub why: String,
}

/// The seam for policy layers: what merges a tenant's layers for a caller. The engine calls it
/// for every request of a tenant, so it answers from memory while nothing changed
/// ([`REFRESH`]). An answer that can't be given is an error, never the tenant's policy alone.
#[async_trait::async_trait]
pub trait PolicyLayers: Send + Sync {
    /// The policy an operation by the principal `actor` runs under: the tenant's policy and the
    /// layers over it, all from one read. It is recorded with [`crate::Store::policy_put`] before it is returned (GOV-03).
    async fn policy_for(&self, engine: &Engine, tenant: &str, actor: &str) -> anyhow::Result<Arc<CompiledPolicy>>;
    /// A tenant-wide policy that is about to be activated, compared with the layers under it.
    async fn check_under(&self, engine: &Engine, tenant: &str, spec: &PolicySpec) -> anyhow::Result<UnderCheck>;
    /// What a spec still lacks to be approved as the tenant-wide policy, besides what the engine
    /// itself asks for. Asked by an approval and by an install that approves a policy.
    async fn unmet(&self, _engine: &Engine, _tenant: &str, _spec_hash: &str) -> anyhow::Result<Option<Unmet>> {
        Ok(None)
    }
    /// Whether `me` may manage the principal `id` of its tenant (its attributes, its keys) while
    /// that is in each of `teams`: the team it is in, the one it is to be in. All are judged by
    /// one read of the layers and of the team of `me`; the answer is that team when its layer
    /// holds `me`, for the write to be held to. A caller held by a layer does not make itself a
    /// principal, or a key of one, that the layer does not hold.
    async fn may_manage(&self, engine: &Engine, me: &Principal, id: &str, teams: &[Option<&str>]) -> anyhow::Result<Option<String>>;
    /// The same layers for an engine with another configuration: nothing merged under the
    /// configuration before is kept.
    fn reconfigured(&self) -> Arc<dyn PolicyLayers>;
    /// A policy of the tenant was activated by this process.
    fn activated(&self, tenant: &str);
    /// A principal of the tenant was updated by this process: it may be in another team.
    fn principal_changed(&self, tenant: &str, principal: &str);
}

/// The refusal of a tenant whose active layers this engine can't apply.
fn cant_apply(tenant: &str, under: &[String]) -> anyhow::Error {
    error::forbidden(format!(
        "tenant {tenant} has active policy layers ({}) that this build of MemHouse can't apply, so its requests are refused rather than run without their restrictions; run a build that has them, or turn them off with `memhouse policy drop-layers`",
        under.join(", ")
    ))
}

impl Engine {
    /// Merge policy layers with `layers` (POL-06).
    pub fn with_policy_layers(mut self, layers: Arc<dyn PolicyLayers>) -> Engine {
        self.policy_layers = Some(layers);
        // What an active spec compiles to depends on it ([`Engine::policy_running`]), so what an
        // engine without layers has cached is not this one's, nor the other way round.
        self.policies = Default::default();
        self
    }

    /// The policy an operation by `actor`, an authenticated principal's id, runs under: the
    /// tenant's, or what [`PolicyLayers`] merges over it. Without one, a tenant that has an
    /// active layer is refused.
    pub async fn policy_for_actor(&self, tenant: &str, actor: Option<&str>) -> anyhow::Result<Arc<CompiledPolicy>> {
        // A pinned engine (an evaluation replay) runs its one policy.
        let pinned = self.policy_pin.as_deref().is_some_and(|(t, _)| t == tenant);
        match (&self.policy_layers, actor) {
            _ if pinned => self.policy_for(tenant).await,
            // Not handed the tenant's policy as this engine has it: that is another read than the
            // one of the layers, and of the two together no state of the tenant need have existed.
            (Some(l), Some(actor)) => {
                served_tenant(tenant)?;
                l.policy_for(self, tenant, actor).await
            }
            (Some(_), None) => self.policy_for(tenant).await,
            (None, _) => match self.policy_and_layers(tenant).await? {
                (org, under) if under.is_empty() => Ok(org),
                (_, under) => Err(cant_apply(tenant, &under)),
            },
        }
    }

    /// [`PolicyLayers::unmet`], if there are any.
    pub(crate) async fn policy_unmet(&self, tenant: &str, spec_hash: &str) -> anyhow::Result<Option<Unmet>> {
        match &self.policy_layers {
            Some(l) => l.unmet(self, tenant, spec_hash).await,
            None => Ok(None),
        }
    }

    /// A tenant-wide policy that is about to be activated (`None`: the default policy) and the
    /// layers under it. Without [`PolicyLayers`] nothing can say what it overrides in them, so a
    /// tenant that has any is refused, and one that has none is held to that: the answer carries
    /// the activations it was read from, for the commit to compare (`if_layers`).
    pub(crate) async fn check_under(&self, tenant: &str, spec: Option<&PolicySpec>) -> anyhow::Result<Option<UnderCheck>> {
        match (&self.policy_layers, spec) {
            (Some(l), Some(spec)) => Ok(Some(l.check_under(self, tenant, spec).await?)),
            (Some(_), None) => Ok(None),
            (None, _) => {
                let layers: Vec<(String, PolicyBase)> = self
                    .policy_source
                    .active_layers_at(tenant)
                    .await?
                    .iter()
                    .map(|(a, r)| (layer_key_of(&r.spec), PolicyBase { activation: *a, version: Some(r.version) }))
                    .collect();
                let under: Vec<String> = layers.iter().map(|(k, _)| k.clone()).filter(|k| !k.is_empty()).collect();
                if under.is_empty() {
                    Ok(Some(UnderCheck { layers, ..Default::default() }))
                } else {
                    Err(cant_apply(tenant, &under))
                }
            }
        }
    }

    /// Turn off every layer under a tenant's policy, each with a `policy.rollback` audit event;
    /// their versions stay stored. Returns their keys. For an operator who runs a build without
    /// [`PolicyLayers`] on a database that has layers.
    pub async fn policy_drop_layers(&self, tenant: &str, by: &str) -> anyhow::Result<Vec<String>> {
        let by = approver_name(by)?;
        let dropped = self.drop_layers(tenant, by).await;
        // Whatever came of it: some may be turned off when a later step fails.
        self.policy_activated(tenant);
        dropped
    }

    async fn drop_layers(&self, tenant: &str, by: &str) -> anyhow::Result<Vec<String>> {
        const ROUNDS: usize = 5;
        let mut dropped = vec![];
        // Read again until none is left: another process may activate one meanwhile, and the
        // answer is that the tenant has none. The last read follows the last round.
        for round in 0..=ROUNDS {
            let active = self.policy_source.active_layers_at(tenant).await?;
            let under: Vec<_> = active.into_iter().map(|(a, r)| (a, layer_key_of(&r.spec), r)).filter(|(_, l, _)| !l.is_empty()).collect();
            if under.is_empty() {
                return Ok(dropped);
            }
            if round == ROUNDS {
                break;
            }
            for (activation, layer, rec) in under {
                let compiled = self.policy_for(tenant).await?.version.clone();
                let detail = json!({ "from": rec.version, "to": null, "compiled": compiled, "layer": layer });
                let change = LayerChange::Activate { version: None, action: "rollback".into() };
                let commit = PolicyCommit {
                    if_last: Some(Some(PolicyBase { activation, version: Some(rec.version) })),
                    audit: vec![policy_event(by, "policy.rollback", detail)],
                    ..PolicyCommit::new(tenant, &layer, change, by, &compiled)
                };
                self.policy_source.commit(&commit).await?;
                if !dropped.contains(&layer) {
                    dropped.push(layer);
                }
            }
        }
        Err(error::conflict(format!(
            "layers of tenant {tenant} are being activated while this command turns them off ({} turned off so far), and some are still active: stop whoever approves them, then run it again",
            dropped.join(", ")
        )))
    }

    /// Forget what this process remembers of a tenant's policies, after an activation.
    pub fn policy_activated(&self, tenant: &str) {
        self.policies.invalidate(tenant);
        if let Some(l) = &self.policy_layers {
            l.activated(tenant);
        }
    }
}

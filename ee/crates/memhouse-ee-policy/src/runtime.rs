// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! Layers at run time: what a caller under a team's or an agent's layer runs (POL-06).
//!
//! A caller's merged policy is cached per (team, agent) next to the tenant's active layers, which
//! are read again every [`REFRESH`] and at once after an activation in the tenant. Which team a
//! caller is in is remembered between two reads of the layers, and forgotten by the engine that
//! updates the principal: a move between teams applies at once on that engine and within
//! [`REFRESH`] on the others.
//!
//! A principal's `team` is stored as it was given: it is also an authorisation scope, compared
//! exactly with the team on records. The layer of a team is looked up by the trimmed value
//! ([`team_id`]), so two stored teams that differ only in the spaces around them are one team to
//! the policy layers and two to record access.

use crate::merge::{effective, Effective, Link, Mode, Org};
use crate::spec::{Layer, LayerSpec};
use crate::Layers;
use memhouse_core::error;
use memhouse_core::identity::Principal;
use memhouse_core::policy::{compile_kept, team_id, CompiledPolicy, PolicyLayers, PolicySpec, PolicySpecRecord, UnderCheck, Unmet, REFRESH};
use memhouse_core::template_install::PolicyBase;
use memhouse_core::{Config, Engine};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Callers remembered per tenant between two reads of its layers.
const MAX_CALLERS: usize = 4096;

/// An active spec of a tenant, read.
pub(crate) struct Active {
    pub layer: Layer,
    pub rec: PolicySpecRecord,
    /// The spec; of a tenant's policy that no longer compiles here, the settings kept.
    pub spec: LayerSpec,
    /// What runs of a tenant's policy that no longer compiles here.
    pub kept: Option<CompiledPolicy>,
}

/// One read of a tenant's active layers.
#[derive(Default)]
pub(crate) struct ActiveLayers {
    pub layers: Vec<Active>,
    /// The last activation of each active layer, by layer key, in key order: what a command that
    /// read the layers holds its commit to (`PolicyCommit::if_layers`).
    pub bases: Vec<(String, PolicyBase)>,
}

/// The active spec of every layer of a tenant, read now. A team's or agent's layer that can't be
/// read is an error: its callers would run without its restrictions. `leaving`: the layer a
/// command turns off, whose spec is not needed. Of the tenant's own policy, what still compiles is
/// kept, or the default policy runs if nothing does, as the open source engine has it.
pub(crate) async fn layers_now(engine: &Engine, tenant: &str, leaving: Option<&Layer>) -> anyhow::Result<ActiveLayers> {
    let mut out = ActiveLayers::default();
    for (activation, rec) in engine.policy_source.active_layers_at(tenant).await? {
        let layer = Layer::of_stored(&rec.spec);
        out.bases.push((layer.key(), PolicyBase { activation, version: Some(rec.version) }));
        let spec = serde_json::from_value::<LayerSpec>(rec.spec.clone());
        if layer == Layer::Org && !spec.as_ref().is_ok_and(|s| s.compile(&engine.cfg, tenant, Some(rec.version)).is_ok()) {
            if let Some(k) = compile_kept(&rec.spec, &rec.spec_hash, &engine.cfg, tenant, rec.version) {
                out.layers.push(Active { layer, rec, spec: LayerSpec { team: None, agent: None, spec: k.spec }, kept: Some(k.policy) });
                continue;
            }
        }
        match spec {
            Ok(spec) => out.layers.push(Active { layer, rec, spec, kept: None }),
            Err(e) if layer == Layer::Org || Some(&layer) == leaving => {
                tracing::error!("tenant {tenant}: active policy v{} of the {} layer can't be read, so it is not applied: {e}", rec.version, layer.label())
            }
            Err(e) => anyhow::bail!("active policy v{} of the {} layer can't be read, so what its callers may do is not known: {e}", rec.version, layer.label()),
        }
    }
    out.bases.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

impl Active {
    pub(crate) fn link(&self, mode: Mode) -> Link<'_> {
        Link { label: self.layer.label(), spec: &self.spec, version: Some(self.rec.version), mode }
    }
}

/// The tenant's own policy among the active layers, to merge the others over.
pub(crate) fn org_of(active: &[Active]) -> Option<Org<'_>> {
    find(active, &Layer::Org).map(|a| Org { spec: &a.spec, version: Some(a.rec.version), kept: a.kept.as_ref() })
}

pub(crate) fn find<'a>(active: &'a [Active], layer: &Layer) -> Option<&'a Active> {
    active.iter().find(|a| a.layer == *layer)
}

/// What a caller in `team` with the id `agent` runs under, from the active layers.
pub(crate) fn chain(cfg: &Config, tenant: &str, active: &[Active], team: Option<&str>, agent: Option<&str>) -> Effective {
    let org = org_of(active);
    let team = team.and_then(|t| find(active, &Layer::Team(t.to_string())));
    let agent = agent.and_then(|a| find(active, &Layer::Agent(a.to_string())));
    let links: Vec<Link<'_>> = team.into_iter().chain(agent).map(|a| a.link(Mode::Active)).collect();
    effective(cfg, tenant, org, &links)
}

/// The team of a principal of the tenant; none for a caller that is not a stored principal
/// (the operator, an embedded engine's free-form actor). A lookup that fails is an error,
/// never "no team": the caller would run without its team's restrictions.
pub(crate) async fn principal_team(engine: &Engine, tenant: &str, id: &str) -> anyhow::Result<Option<String>> {
    let p = engine.store.principal_get(id).await.map_err(|e| e.context(format!("the team of {id} could not be read, so the policy it runs under is not known")))?;
    Ok(p.filter(|p| p.tenant == tenant).and_then(|p| team_id(p.team.as_deref()).map(str::to_string)))
}

/// The layered part of an engine's policy cache: per tenant, the layers as last read, and how
/// many times the tenant's entry changed hands.
#[derive(Default)]
pub(crate) struct LayeredCache {
    tenants: HashMap<String, Layered>,
    /// Per tenant, counts every time what the cache holds for it is published, dropped or
    /// told that a member changed: a read of the layers stored ([`LayeredCache::publish`]),
    /// an invalidation, a principal forgotten. A read that started before the count moved
    /// is not stored after it, whether it is of the layers or of a caller's team: something
    /// newer than what it read may already be in the cache, or the cache was emptied for a
    /// change the read may not have seen.
    epoch: HashMap<String, u64>,
}

impl LayeredCache {
    pub(crate) fn invalidate(&mut self, tenant: &str) {
        self.tenants.remove(tenant);
        self.moved(tenant);
    }

    /// A principal of the tenant was written: its team is asked of the store again, and a
    /// lookup of it that is under way does not put back what it read.
    pub(crate) fn forget_member(&mut self, tenant: &str, id: &str) {
        if let Some(l) = self.tenants.get_mut(tenant) {
            l.teams.remove(id);
        }
        self.moved(tenant);
    }

    fn moved(&mut self, tenant: &str) {
        *self.epoch.entry(tenant.to_string()).or_default() += 1;
    }

    fn epoch(&self, tenant: &str) -> u64 {
        self.epoch.get(tenant).copied().unwrap_or(0)
    }

    /// Store a read of the tenant's layers that started at `epoch`, and answer with the
    /// layers to use. If the count moved since (another read was published, or the entry
    /// was invalidated), the read is answered as it is and not stored. It is not replaced
    /// by the cached layers either: which of two overlapping reads saw the later state is
    /// not known from their order of arrival (the one published first may have been read
    /// first or last), while this read is of the store after the request began, which is
    /// all a request is owed. Leaving the cache alone is safe: its entry is read again
    /// within [`REFRESH`], or at once if it was dropped.
    fn publish(&mut self, tenant: &str, epoch: u64, now: ActiveLayers) -> Arc<ActiveLayers> {
        if self.epoch(tenant) != epoch {
            return Arc::new(now);
        }
        self.moved(tenant);
        if let Some(l) = self.tenants.get_mut(tenant).filter(|l| l.active.bases == now.bases) {
            // Nothing was activated: the merged policies stand. A principal may have changed
            // teams, so who is in which team is read again.
            l.checked = Instant::now();
            l.teams.clear();
            return l.active.clone();
        }
        let active = Arc::new(now);
        self.tenants.insert(tenant.to_string(), Layered { active: active.clone(), effective: HashMap::new(), teams: HashMap::new(), checked: Instant::now() });
        active
    }

    /// Remember a caller's team that was read while the count was `epoch`; false, with
    /// nothing remembered, if it moved since: the layers were read again (and the teams
    /// with them), or the principal was written, after the lookup began, so its answer may
    /// be older than what the entry is now of.
    fn remember_team(&mut self, tenant: &str, epoch: u64, actor: &str, team: Option<String>) -> bool {
        if self.epoch(tenant) != epoch {
            return false;
        }
        let Some(l) = self.tenants.get_mut(tenant) else { return false };
        if l.teams.len() >= MAX_CALLERS {
            l.teams.clear();
        }
        l.teams.insert(actor.to_string(), team);
        true
    }
}

/// A caller's team as [`LayeredPolicies::caller_team_read`] read it from the store, with the count of
/// the tenant's cache entry from before the read: what [`LayeredPolicies::caller_team_keep`] needs to
/// know whether the answer may still be remembered.
pub struct TeamRead {
    tenant: String,
    actor: String,
    pub team: Option<String>,
    epoch: u64,
}

/// A tenant's active layers as an engine last read them, and what it merged from them.
pub(crate) struct Layered {
    /// What the merged policies were built from.
    active: Arc<ActiveLayers>,
    /// The merged policy per (team, agent) that has a layer.
    effective: HashMap<(Option<String>, Option<String>), Arc<CompiledPolicy>>,
    /// The team of each caller seen since the layers were last read.
    teams: HashMap<String, Option<String>>,
    checked: Instant,
}

/// The engine's [`PolicyLayers`]: merges the layers of a tenant for each caller.
#[derive(Default)]
pub struct LayeredPolicies {
    cache: Mutex<LayeredCache>,
}

impl LayeredPolicies {
    /// The active layers, from this engine's cache while it is fresh. A read that was
    /// overtaken between its start and its return is returned but not kept
    /// ([`LayeredCache::publish`]): by an invalidation (an activation in the tenant, by this
    /// engine), after which the next request reads again, or by another read that was
    /// stored meanwhile, which a slower read must not replace with what may be older.
    async fn layer_snapshot(&self, engine: &Engine, tenant: &str) -> anyhow::Result<Arc<ActiveLayers>> {
        let epoch = {
            let m = self.cache.lock().map_err(|_| anyhow::anyhow!("the policy cache is poisoned"))?;
            if let Some(a) = m.tenants.get(tenant).filter(|l| l.checked.elapsed() < REFRESH).map(|l| l.active.clone()) {
                return Ok(a);
            }
            m.epoch(tenant)
        };
        let now = layers_now(engine, tenant, None).await?;
        let mut m = self.cache.lock().map_err(|_| anyhow::anyhow!("the policy cache is poisoned"))?;
        Ok(m.publish(tenant, epoch, now))
    }

    /// [`principal_team`] for a caller, remembered between two reads of the layers.
    /// Only an answer is remembered: after a failed lookup the next request asks again.
    async fn caller_team(&self, engine: &Engine, tenant: &str, actor: &str) -> anyhow::Result<Option<String>> {
        if let Some(t) = self.cache.lock().ok().and_then(|m| m.tenants.get(tenant).and_then(|l| l.teams.get(actor).cloned())) {
            return Ok(t);
        }
        let read = self.caller_team_read(engine, tenant, actor).await?;
        self.caller_team_keep(&read);
        Ok(read.team)
    }

    /// The first half of an uncached [`LayeredPolicies::caller_team`]: the caller's team from the
    /// store, with the count of the tenant's cache entry taken before the read. The two
    /// halves are one lookup, apart so that a test can put a refresh of the layers, or an
    /// update of the principal, between them.
    #[doc(hidden)]
    pub async fn caller_team_read(&self, engine: &Engine, tenant: &str, actor: &str) -> anyhow::Result<TeamRead> {
        let epoch = self.cache.lock().map_err(|_| anyhow::anyhow!("the policy cache is poisoned"))?.epoch(tenant);
        let team = principal_team(engine, tenant, actor).await?;
        Ok(TeamRead { tenant: tenant.to_string(), actor: actor.to_string(), team, epoch })
    }

    /// The second half: remember the answer, unless the tenant's entry was read again or
    /// the principal was written since the lookup began ([`LayeredCache::remember_team`]).
    /// Whether it was remembered.
    #[doc(hidden)]
    pub fn caller_team_keep(&self, read: &TeamRead) -> bool {
        self.cache.lock().is_ok_and(|mut m| m.remember_team(&read.tenant, read.epoch, &read.actor, read.team.clone()))
    }
}

#[async_trait::async_trait]
impl PolicyLayers for LayeredPolicies {
    /// The tenant's policy with the layer of the actor's team and the actor's own layer merged over
    /// it. A caller under neither gets the tenant's policy itself, from the same read of the layers:
    /// a policy read apart from them could be the one from before an activation that also took a
    /// layer away. Nothing is read from the store while the cache is fresh. If the caller's team, or a layer, cannot be read, the call fails.
    async fn policy_for(&self, engine: &Engine, tenant: &str, actor: &str) -> anyhow::Result<Arc<CompiledPolicy>> {
        let active = self.layer_snapshot(engine, tenant).await?;
        let agent = find(&active.layers, &Layer::Agent(actor.to_string())).map(|_| actor.to_string());
        // Who is in which team is asked only where a team has a layer.
        let team = if active.layers.iter().any(|a| matches!(a.layer, Layer::Team(_))) {
            self.caller_team(engine, tenant, actor).await?.filter(|t| find(&active.layers, &Layer::Team(t.clone())).is_some())
        } else {
            None
        };
        let key = (team, agent);
        // From the entry of the layers this request read, as it is kept only there (below):
        // a request whose own read was not stored is answered from that read throughout.
        if let Some(p) = self.cache.lock().ok().and_then(|m| m.tenants.get(tenant).filter(|l| Arc::ptr_eq(&l.active, &active)).and_then(|l| l.effective.get(&key).cloned())) {
            return Ok(p);
        }
        let eff = chain(&engine.cfg, tenant, &active.layers, key.0.as_deref(), key.1.as_deref());
        for p in &eff.problems {
            tracing::error!("tenant {tenant}: {}", p.text());
        }
        // A layer whose restrictions are not all in the merged policy: its callers are refused, as
        // the open source engine refuses them, and not served under what is left.
        if let Some(p) = eff.problems.iter().find(|p| p.lost()) {
            return Err(error::forbidden(format!("tenant {tenant}: {}; approve a version that compiles, or roll the layer back", p.text())));
        }
        // Recorded before any record can carry its version (GOV-03).
        engine.store.policy_put(&eff.policy.line()).await?;
        let p = Arc::new(eff.policy);
        if let Ok(mut m) = self.cache.lock() {
            // Kept only with the layers it was merged from.
            if let Some(l) = m.tenants.get_mut(tenant).filter(|l| Arc::ptr_eq(&l.active, &active)) {
                l.effective.insert(key, p.clone());
            }
        }
        Ok(p)
    }

    async fn check_under(&self, engine: &Engine, tenant: &str, spec: &PolicySpec) -> anyhow::Result<UnderCheck> {
        let spec = LayerSpec { team: None, agent: None, spec: spec.clone() };
        let check = Layers::of(engine).layer_check(tenant, &spec, None).await?;
        let overridden = check.overridden();
        Ok(UnderCheck {
            layers: check.layers,
            overridden: overridden.iter().map(|c| c.to_string()).collect(),
            audit: crate::merge::audit_conflicts(&overridden),
            advice: "Change those layers, or approve with `memhouse-ee layers approve --accept-conflicts` (`accept_conflicts=true`): the stricter value of the tenant's policy then wins and they are shown as overridden".into(),
        })
    }

    async fn unmet(&self, engine: &Engine, tenant: &str, spec_hash: &str) -> anyhow::Result<Option<Unmet>> {
        Layers::of(engine).dry_run_unmet(tenant, spec_hash).await
    }

    /// A caller under its team's layer manages the principals of that team, itself included; one
    /// under a layer of its own manages itself alone, since the layer would hold no other.
    async fn may_manage(&self, engine: &Engine, me: &Principal, id: &str, teams: &[Option<&str>]) -> anyhow::Result<Option<String>> {
        let active = self.layer_snapshot(engine, &me.tenant).await?;
        if id != me.id && find(&active.layers, &Layer::Agent(me.id.clone())).is_some() {
            return Err(error::forbidden(format!("{} is under a policy layer of its own, which would not hold {id}: it does not manage other principals", me.id)));
        }
        // As stored now, not as the caller's key was read.
        let Some(own) = principal_team(engine, &me.tenant, &me.id).await? else { return Ok(None) };
        if find(&active.layers, &Layer::Team(own.clone())).is_none() {
            return Ok(None);
        }
        if teams.iter().any(|t| team_id(*t) != Some(own.as_str())) {
            return Err(error::forbidden(format!("this principal is under the policy layer of the team {own}, so the principals it manages are in that team, itself included")));
        }
        Ok(Some(own))
    }

    fn reconfigured(&self) -> Arc<dyn PolicyLayers> {
        Arc::new(LayeredPolicies::default())
    }

    fn activated(&self, tenant: &str) {
        // Counted, so a read of the layers that is under way does not put back what it read
        // before this.
        if let Ok(mut m) = self.cache.lock() {
            m.invalidate(tenant);
        }
    }

    fn principal_changed(&self, tenant: &str, principal: &str) {
        if let Ok(mut m) = self.cache.lock() {
            m.forget_member(tenant, principal);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Findings 4907425682 and 4907425689: the cache's count moves with every read stored,
    /// every invalidation and every principal forgotten, and whatever began before it moved
    /// is not stored after: a slower read of the layers, a lookup of a caller's team.
    #[test]
    fn the_layered_cache_keeps_nothing_that_was_overtaken() {
        let mut c = LayeredCache::default();
        let start = c.epoch("acme");
        // Two reads begin together; the first to return is stored, the second is not.
        let first = c.publish("acme", start, ActiveLayers::default());
        assert!(Arc::ptr_eq(&first, &c.tenants["acme"].active));
        let second = c.publish("acme", start, ActiveLayers::default());
        assert!(!Arc::ptr_eq(&second, &c.tenants["acme"].active) && Arc::ptr_eq(&first, &c.tenants["acme"].active));
        // A lookup that began after the read was stored is remembered.
        let begun = c.epoch("acme");
        assert_ne!(begun, start);
        assert!(c.remember_team("acme", begun, "agent:a", Some("support".into())));
        assert_eq!(c.tenants["acme"].teams.len(), 1);
        // The layers are read again and found the same: the entry stays, its teams go, and
        // a lookup from before that read does not put its answer back.
        let again = c.publish("acme", begun, ActiveLayers::default());
        assert!(Arc::ptr_eq(&again, &first) && c.tenants["acme"].teams.is_empty());
        assert!(!c.remember_team("acme", begun, "agent:b", Some("support".into())));
        assert!(c.tenants["acme"].teams.is_empty());
        // A principal forgotten: its team goes, and a lookup under way is not remembered.
        let begun = c.epoch("acme");
        assert!(c.remember_team("acme", begun, "agent:a", Some("support".into())));
        c.forget_member("acme", "agent:a");
        assert!(c.tenants["acme"].teams.is_empty() && !c.remember_team("acme", begun, "agent:a", Some("support".into())));
        // An invalidation: neither a read nor a lookup from before it is stored.
        let begun = c.epoch("acme");
        c.invalidate("acme");
        assert!(!c.remember_team("acme", begun, "agent:a", None));
        c.publish("acme", begun, ActiveLayers::default());
        assert!(!c.tenants.contains_key("acme"));
        // Another tenant's count is its own.
        assert_eq!(c.epoch("other"), 0);
    }
}

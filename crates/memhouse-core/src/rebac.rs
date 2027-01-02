// SPDX-License-Identifier: Apache-2.0
//! Access by relationship (G27, ACC-01 to ACC-04, ACC-09, ADR 0005): [`RebacAuthorizer`] asks the
//! role and scope rules first ([`ScopeAuthorizer`]) and then, for an agent or a user, whether a
//! chain of [relationships](crate::relations) leads to the subject. It only ever takes away: what
//! the role and scope rules deny stays denied.
//!
//! **Freshness (ACC-03, TR-GW-04).** The relationships that matter for one principal and one
//! subject are cached with the number of the tenant's change they were read at. That number is read
//! again at most [`CHECK`] after the last time, so a relationship ended through any process stops
//! counting here within that time, and at once in the process that ended it. It is a read of one
//! indexed row a second for each tenant in use, and needs no connection that stays open (a pooler
//! in transaction mode would break `LISTEN`, ADR 0006). The decision itself is taken anew for every
//! request from the cached relationships, so their validity ends on time whatever the cache holds.

use crate::access::{AccessRequest, Authorizer, Decision, Operation, ScopeAuthorizer};
use crate::config::{Config, RelationshipAccess};
use crate::identity::{Identity, Principal};
use crate::relations::{evaluate, Ask, Relationship, Right};
use crate::traits::Store;
use crate::types::ForgetScope;
use chrono::Utc;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How old the known number of a tenant's newest change may be.
pub const CHECK: Duration = Duration::from_secs(1);
/// How long cached relationships are used without reading them again, whatever that number says:
/// one that starts to hold later is not among them.
pub const LIFETIME: Duration = Duration::from_secs(5);
/// Entries kept in each cache; a full one starts again empty.
const ENTRIES: usize = 20_000;

/// Values read from the store, each with the moment before it was read.
struct Recent<K, V>(Mutex<HashMap<K, (Instant, V)>>);

impl<K: std::hash::Hash + Eq, V: Clone> Recent<K, V> {
    fn new() -> Self {
        Recent(Mutex::new(HashMap::new()))
    }

    fn get(&self, key: &K, within: Duration) -> Option<V> {
        let m = self.0.lock().ok()?;
        m.get(key).filter(|(at, _)| at.elapsed() < within).map(|(_, v)| v.clone())
    }

    fn put(&self, key: K, at: Instant, value: V) {
        if let Ok(mut m) = self.0.lock() {
            if m.len() >= ENTRIES {
                m.clear();
            }
            m.insert(key, (at, value));
        }
    }

    fn forget(&self, key: &K) {
        if let Ok(mut m) = self.0.lock() {
            m.remove(key);
        }
    }
}

/// (tenant, principal, subject)
type Pair = (String, String, String);

pub struct RebacAuthorizer {
    scope: ScopeAuthorizer,
    access: RelationshipAccess,
    store: Arc<dyn Store>,
    changed: Recent<String, u64>,
    reaching: Recent<Pair, (u64, Arc<Vec<Relationship>>)>,
    users: Recent<String, Option<Principal>>,
}

impl RebacAuthorizer {
    pub fn new(cfg: &Config, store: Arc<dyn Store>) -> RebacAuthorizer {
        RebacAuthorizer { scope: ScopeAuthorizer::new(cfg), access: cfg.access.relationships.clone(), store, changed: Recent::new(), reaching: Recent::new(), users: Recent::new() }
    }

    /// The number of the tenant's newest change, known to be at least `at_least` (TR-AZ-03).
    async fn change(&self, tenant: &str, at_least: u64) -> anyhow::Result<u64> {
        let key = tenant.to_string();
        if let Some(n) = self.changed.get(&key, CHECK).filter(|n| *n >= at_least) {
            return Ok(n);
        }
        let at = Instant::now();
        let n = self.store.relationships_changed(tenant).await?;
        self.changed.put(key, at, n);
        anyhow::ensure!(n >= at_least, "change {at_least} of the relationships is not known here; the newest is {n}");
        Ok(n)
    }

    async fn relationships(&self, tenant: &str, principal: &str, subject: &str, at_least: u64) -> anyhow::Result<Arc<Vec<Relationship>>> {
        // The number is read before the relationships: if a change comes between the two, the
        // entry has the older number and is read again once the newer one is seen.
        let changed = self.change(tenant, at_least).await?;
        let key = (tenant.to_string(), principal.to_string(), subject.to_string());
        if let Some((_, r)) = self.reaching.get(&key, LIFETIME).filter(|(n, _)| *n == changed) {
            return Ok(r);
        }
        let at = Instant::now();
        let r = Arc::new(self.store.relationships_reaching(tenant, principal, subject, Utc::now()).await?);
        self.reaching.put(key, at, (changed, r.clone()));
        Ok(r)
    }

    /// The stored principal of the user an agent acts for, if there is one.
    async fn user(&self, id: &str) -> anyhow::Result<Option<Principal>> {
        let key = id.to_string();
        if let Some(p) = self.users.get(&key, CHECK) {
            return Ok(p);
        }
        let at = Instant::now();
        let p = self.store.principal_get(id).await?;
        self.users.put(key, at, p.clone());
        Ok(p)
    }

    /// ACC-09: an agent that acts for a user gets no more than that user would. What the agent
    /// itself may do was decided before; here the limits of the user's principal are added.
    async fn within_user(&self, d: &mut Decision, user: &str, subject: &str, req: &AccessRequest) -> anyhow::Result<Option<(&'static str, String)>> {
        let Some(p) = self.user(user).await? else { return Ok(None) };
        if p.tenant != d.tenant || p.disabled_at.is_some() {
            return Ok(Some(("user", format!("{user}, for whom this call is made, has no access to this tenant"))));
        }
        if subject != user && !p.may_use_subject(subject) {
            return Ok(Some(("subject", format!("subject {subject} is outside the subjects of {user}, for whom this call is made"))));
        }
        if !p.kinds.is_empty() {
            if let Some(k) = req.kinds.iter().find(|k| !p.kinds.contains(k)) {
                return Ok(Some(("kind", format!("kind {k} is not allowed for {user}, for whom this call is made"))));
            }
            let both: Vec<_> = if d.kinds.is_empty() { p.kinds.clone() } else { d.kinds.iter().filter(|k| p.kinds.contains(k)).copied().collect() };
            if both.is_empty() {
                return Ok(Some(("kind", format!("this agent and {user}, for whom this call is made, have no kind in common"))));
            }
            d.kinds = both;
        }
        if let Some(l) = req.labels.iter().find(|l| p.denied_labels.contains(l)) {
            return Ok(Some(("label", format!("label {l} is denied to {user}, for whom this call is made"))));
        }
        d.denied_labels.extend(p.denied_labels);
        d.denied_labels.sort();
        d.denied_labels.dedup();
        Ok(None)
    }

    /// Why the request is refused, or nothing; narrows the decision on the way.
    async fn refusal(&self, d: &mut Decision, who: &Identity, req: &AccessRequest) -> anyhow::Result<Option<(&'static str, String)>> {
        // Administrators operate the deployment (erasure, review, audit); listed principals, such
        // as the one of a context provider, are bounded by their subjects alone, unless they act
        // for a user.
        let for_itself = who.user.as_deref().is_none_or(|u| u == who.id());
        if who.is_admin() || (for_itself && self.access.exempt.iter().any(|p| p == who.id())) {
            return Ok(None);
        }
        let Some(subject) = &req.subject else {
            // Everything one author wrote lies in subjects nobody asked about.
            return Ok(match req.op {
                Some(Operation::Forget(s)) if s != ForgetScope::Record => {
                    Some(("relationship", format!("forgetting by {} reaches subjects without a relationship to them; an administrator can do it", s.as_str())))
                }
                _ => None,
            });
        };
        if let Some(user) = who.user.as_deref().filter(|u| *u != who.id()) {
            if let Some(why) = self.within_user(d, user, subject, req).await? {
                return Ok(Some(why));
            }
        }
        // Whose relationships count: the user's, where there is one. An agent's own grants are its
        // permissions, subjects, kinds and labels.
        let principal = who.user.as_deref().unwrap_or(who.id());
        if principal == subject {
            d.reasons.push(format!("{subject} is the caller's own subject"));
            return Ok(None);
        }
        if !self.access.decides(subject) {
            return Ok(None);
        }
        let right = if req.op.is_some_and(|o| o.is_read()) { Right::Read } else { Right::Write };
        let found = self.relationships(&d.tenant, principal, subject, req.relationships_at).await?;
        let ask = Ask { tenant: &d.tenant, principal, subject, right, purpose: req.purpose.as_deref(), at: Utc::now() };
        Ok(match evaluate(&found, &self.access.relations, &ask) {
            Some(chain) => {
                d.reasons.push(format!("{principal} is related to {subject} by {}", chain.ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", ")));
                d.relationships = chain.ids;
                None
            }
            None => {
                let (may, purpose) = (if right == Right::Read { "read" } else { "write" }, req.purpose.as_ref().map(|p| format!(" for the purpose {p:?}")).unwrap_or_default());
                Some(("relationship", format!("no relationship lets {principal} {may} {subject}{purpose}")))
            }
        })
    }
}

#[async_trait::async_trait]
impl Authorizer for RebacAuthorizer {
    fn name(&self) -> &str {
        "rebac"
    }

    async fn authorize(&self, who: &Identity, req: &AccessRequest) -> Decision {
        let mut d = self.scope.authorize(who, req).await;
        if !d.allowed {
            return d;
        }
        let refused = self.refusal(&mut d, who, req).await.unwrap_or_else(|e| {
            tracing::warn!("access could not be decided: {e:#}");
            Some((crate::access::UNDECIDED, "the relationships could not be read, so access was not decided".into()))
        });
        if let Some((rule, why)) = refused {
            d.allowed = false;
            d.rule = rule.into();
            d.reasons = vec![why];
            d.relationships.clear();
        }
        d
    }

    fn relationships_changed(&self, tenant: &str) {
        self.changed.forget(&tenant.to_string());
    }
}

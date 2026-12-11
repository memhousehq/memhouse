// SPDX-License-Identifier: Apache-2.0
//! The sync engine (G23; TPL-07, TR-TPL-06): what a [`ContextProvider`] pulled, written
//! through the normal pipeline.
//!
//! Every write and every deletion here is a call on [`Caller`] as the provider's own
//! principal (`agent:provider-<name>`), so the authorizer decides it, the write gate screens
//! and redacts it, the tenant's policy applies and the audit log names the provider. The
//! engine itself only keeps the external-id map and the provider's state:
//!
//! - a fact not seen before is `remember`ed;
//! - a fact whose text changed is `revise`d: the new record supersedes the old one;
//! - a fact that is gone outside is forgotten by its record's id;
//! - an object deleted outside that has a subject of its own has that subject erased
//!   (`forget` by subject: a deletion request with its certificate and ledger rows; what a
//!   legal hold keeps stays and is reported as `held`);
//! - a deleted object leaves a tombstone in the map, and a record deleted here (a forget,
//!   retention) turns its row into one: nothing of either is written again by a later sync.
//!
//! The cursor is saved after every page, so an interrupted sync continues where it stopped
//! and a page applied twice changes nothing: each row of the map is written right after the
//! write it stands for, and a record carries the hash of the fact it was written from, so a
//! write whose row was lost is found again instead of made again.
//!
//! A sync holds its provider's lease. Before each change it applies it looks whether the
//! provider still exists, the lease is still its own and the principal is still enabled, and
//! every write to the map is refused by the store once the lease is not held: a provider
//! that was removed, or a sync that another took over from, stops there.

use crate::http::ReqwestClient;
use chrono::{DateTime, Utc};
use memhouse_core::caller::Caller;
use memhouse_core::engine::content_hash;
use memhouse_core::error::{self, ErrorCode};
use memhouse_core::identity::{perm, Identity, Principal, Via};
use memhouse_core::intake::AuditEntry;
use memhouse_core::provider::*;
use memhouse_core::types::*;
use memhouse_core::Engine;
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use uuid::Uuid;

/// How long a sync holds its provider; renewed with every page.
pub const LEASE_SECS: u64 = 300;
/// Pages of ids one comparison reads at most (a snapshot page holds up to 250 ids).
const SNAPSHOT_PAGES: usize = 20_000;

/// The lease a run holds, as the store gave it. A record without one (never leased) gets a
/// value that no row carries, so the store refuses its writes.
fn held(rec: &ProviderRecord) -> chrono::DateTime<Utc> {
    rec.lease_until.unwrap_or(chrono::DateTime::UNIX_EPOCH)
}

/// Reads an environment variable; tests give a map instead of changing the process's own.
pub type Env = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The principal a provider writes as.
pub fn principal_id(name: &str) -> String {
    format!("agent:provider-{name}")
}

/// The source label of everything a provider writes: `memhouse forget --source` removes it.
pub fn source_label(name: &str) -> String {
    format!("provider:{name}")
}

/// What `memhouse provider add` asks for.
#[derive(Debug, Clone)]
pub struct AddProvider {
    pub tenant: Option<String>,
    pub name: String,
    pub kind: String,
    pub config: ProviderConfig,
}

#[derive(Debug, Clone, Copy)]
pub struct RunOptions {
    /// Pages to pull before yielding; the next run continues from the cursor.
    pub max_pages: usize,
    pub page_size: usize,
    /// Start again from the beginning. The id map is kept, so nothing is written twice and
    /// nothing deleted comes back.
    pub full: bool,
    /// Let a comparison of ids delete more than `[providers] max_delete_fraction`.
    pub allow_mass_delete: bool,
    /// Compare ids now, whatever `[providers] reconcile_interval_secs` says.
    pub reconcile: bool,
}

impl RunOptions {
    pub fn of(cfg: &memhouse_core::config::ProvidersConfig) -> RunOptions {
        RunOptions { max_pages: cfg.max_pages_per_run, page_size: cfg.page_size, full: false, allow_mass_delete: false, reconcile: false }
    }
}

#[derive(Clone)]
pub struct Syncer {
    pub engine: Engine,
    http: Arc<dyn HttpClient>,
    env: Env,
}

/// A subject is built from an outside id: one that is empty, long or holds anything but
/// letters, digits and `-_.:@` is left out rather than made part of a subject.
fn id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 100 && id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:@".contains(c))
}

/// What a fact is compared by between syncs: its kind and text (and a structured form the
/// provider gave it).
fn fact_hash(f: &ExternalFact) -> String {
    let structured = f.structured.as_ref().map(|s| format!("{}\u{1f}{}", s.record_type, s.attrs)).unwrap_or_default();
    content_hash(&format!("{}\u{1f}{}\u{1f}{structured}", f.kind.as_str(), f.content))
}

fn forbidden(e: &anyhow::Error) -> bool {
    error::code_of(e) == ErrorCode::Forbidden
}

/// Whether a record is the one this provider wrote for this fact of this object.
fn written_for(m: &Memory, provider: &str, o: &ObjectRef, facet: &str) -> bool {
    let p = &m.metadata["provider"];
    m.source == source_label(provider) && p["object"] == json!(o.object) && p["id"] == json!(o.id) && p["facet"] == json!(facet)
}

/// One run's working state.
struct Run<'a> {
    rec: &'a ProviderRecord,
    /// The lease as it is now (renewed with every page): what the map is written under.
    lease: DateTime<Utc>,
    caller: Caller,
    objects: HashMap<&'static str, ObjectType>,
    counts: SyncCounts,
}

impl Syncer {
    /// A syncer on the network, reading credentials from the process's environment.
    pub fn new(engine: Engine) -> anyhow::Result<Syncer> {
        let http = Arc::new(ReqwestClient::new(engine.cfg.providers.http_timeout_secs)?);
        Ok(Syncer { engine, http, env: Arc::new(|name| std::env::var(name).ok().filter(|v| !v.is_empty())) })
    }

    pub fn with_http(mut self, http: Arc<dyn HttpClient>) -> Syncer {
        self.http = http;
        self
    }

    pub fn with_env(mut self, vars: HashMap<String, String>) -> Syncer {
        self.env = Arc::new(move |name| vars.get(name).cloned());
        self
    }

    fn tenant(&self, t: &Option<String>) -> String {
        t.clone().unwrap_or_else(|| self.engine.cfg.memory.tenant.clone())
    }

    /// Add a provider, or change the configuration of one that exists: its cursor, its
    /// schedule, its lease and its id map are kept, also when a sync of it is under way. A
    /// cursor is its connector's to read under the new configuration (HubSpot starts its
    /// round again when the object types changed). Creates its principal: an agent that
    /// commits its writes (an audited grant, GOV-08) and may use only the subjects under the
    /// provider's prefix.
    pub async fn add(&self, req: AddProvider, by: &str) -> anyhow::Result<ProviderRecord> {
        let tenant = self.tenant(&req.tenant);
        if !name_ok(&req.name) {
            return Err(error::invalid("a provider's name is 1 to 40 lower-case letters, digits and '-'"));
        }
        let Some(d) = crate::descriptor(&req.kind) else {
            return Err(error::invalid(format!("unknown provider kind {:?} (known: {})", req.kind, crate::KINDS.join(", "))));
        };
        let mut config = req.config;
        config.check()?;
        if config.base_url.is_none() && d.default_base_url.is_none() {
            return Err(error::invalid(format!("{} has no default base URL: give the account's own (--base-url)", req.kind)));
        }
        if let Some(unknown) = config.objects.iter().find(|o| !d.objects.iter().any(|t| t.name == o.as_str())) {
            let known: Vec<&str> = d.objects.iter().map(|t| t.name).collect();
            return Err(error::invalid(format!("{} has no object type {unknown:?} (known: {})", req.kind, known.join(", "))));
        }
        config.objects.sort();
        config.objects.dedup();
        let existing = self.engine.store.provider_get(&tenant, &req.name).await?;
        if let Some(e) = &existing {
            if e.kind != req.kind {
                return Err(error::conflict(format!("provider {} exists and is a {} provider; remove it first to make it a {} one", req.name, e.kind, req.kind)));
            }
            if e.config.subject_prefix != config.subject_prefix {
                return Err(error::conflict(format!(
                    "provider {} maps its objects to subjects under {:?}; the prefix can't be changed while its id map exists (remove the provider first)",
                    req.name, e.config.subject_prefix
                )));
            }
        }
        let principal = principal_id(&req.name);
        let grant = memhouse_core::admin::PrincipalRequest {
            name: Some(format!("Context provider {} ({})", req.name, req.kind)),
            subjects: vec![format!("{}*", config.subject_prefix)],
            can_commit: true,
            ..Default::default()
        };
        let p = self.engine.principal_put(&tenant, &principal, &grant, by).await?;
        // Removing a provider disables its principal: adding it anew enables it again. One
        // that an administrator disabled while the provider exists stays disabled.
        if existing.is_none() && p.disabled_at.is_some() {
            self.engine.principal_set_disabled(&tenant, &principal, false, by).await?;
        }
        let now = Utc::now();
        // The row of a new provider. Of one that exists the store takes the configuration and
        // the principal from it and nothing else: its cursor, its schedule and its lease may be
        // changing under a sync right now, and are not this call's to write.
        let new = ProviderRecord {
            tenant: tenant.clone(),
            name: req.name.clone(),
            kind: req.kind.clone(),
            principal_id: principal,
            config,
            enabled: true,
            state: SyncState { status: "never".into(), ..Default::default() },
            next_due_at: Some(now),
            lease_until: None,
            created_at: now,
            created_by: by.into(),
            updated_at: now,
        };
        // The name of the credential's variable is recorded; its value is never read here.
        let detail = json!({
            "provider": new.name, "kind": new.kind, "principal": new.principal_id, "base_url": new.config.base_url, "secret_env": new.config.secret_env,
            "account": new.config.account, "subject_prefix": new.config.subject_prefix, "objects": new.config.objects, "interval_secs": new.config.interval_secs,
            "propagate_deletions": new.config.propagate_deletions, "labels": new.config.labels,
        });
        self.engine.store.provider_configure(&new, &AuditEntry { actor: by.into(), action: "provider.add".into(), subject: None, memory_id: None, detail }).await
    }

    /// Remove a provider and its id map. The records it wrote stay (they are the tenant's
    /// memory); its principal is disabled, so nothing can write as it again.
    pub async fn remove(&self, tenant: Option<String>, name: &str, by: &str) -> anyhow::Result<bool> {
        let tenant = self.tenant(&tenant);
        let Some(rec) = self.engine.store.provider_get(&tenant, name).await? else { return Ok(false) };
        let audit = AuditEntry {
            actor: by.into(),
            action: "provider.remove".into(),
            subject: None,
            memory_id: None,
            detail: json!({ "provider": name, "kind": rec.kind, "principal": rec.principal_id }),
        };
        let removed = self.engine.store.provider_delete(&tenant, name, &audit).await?;
        if removed && self.engine.store.principal_get(&rec.principal_id).await?.is_some_and(|p| p.tenant == tenant && p.disabled_at.is_none()) {
            self.engine.principal_set_disabled(&tenant, &rec.principal_id, true, by).await?;
        }
        Ok(removed)
    }

    /// Turn scheduled syncs of a provider on or off. A sync started by hand runs either way.
    pub async fn set_enabled(&self, tenant: Option<String>, name: &str, enabled: bool, by: &str) -> anyhow::Result<ProviderRecord> {
        let tenant = self.tenant(&tenant);
        let action = if enabled { "provider.enable" } else { "provider.disable" };
        let audit = AuditEntry { actor: by.into(), action: action.into(), subject: None, memory_id: None, detail: json!({ "provider": name }) };
        // One statement on `enabled` alone: a sync under way keeps its cursor and its lease.
        self.engine.store.provider_set_enabled(&tenant, name, enabled, Utc::now(), &audit).await?.ok_or_else(|| error::not_found(format!("provider {name} not found")))
    }

    /// A tenant's providers, each with the size of its id map by status.
    pub async fn list(&self, tenant: Option<String>) -> anyhow::Result<Vec<ProviderInfo>> {
        self.engine.provider_infos(&self.tenant(&tenant)).await
    }

    /// The connector of a stored provider, with its credential read from the environment.
    /// The error names the variable, never a value.
    pub fn build(&self, rec: &ProviderRecord) -> Result<Arc<dyn ContextProvider>, String> {
        let name = &rec.config.secret_env;
        if !env_name_ok(name) {
            return Err("the stored configuration names no valid environment variable for the credential".into());
        }
        let secret = (self.env)(name).ok_or_else(|| format!("the environment variable {name} is not set: it holds this provider's credential"))?;
        crate::build(&rec.kind, &rec.config, Secret::new(secret), self.http.clone()).map_err(|e| format!("{e:#}"))
    }

    /// Sync one provider now: take its lease, run, release. Refused while another sync of it
    /// is under way. The record returned is the outcome as it was saved: when the state could
    /// not be saved or the lease not released (the store failed, the provider was removed,
    /// another sync took over), that is the error, not a record nobody stored.
    pub async fn sync(&self, tenant: Option<String>, name: &str, opts: RunOptions) -> anyhow::Result<ProviderRecord> {
        let tenant = self.tenant(&tenant);
        let store = &self.engine.store;
        if store.provider_get(&tenant, name).await?.is_none() {
            return Err(error::not_found(format!("provider {name} not found")));
        }
        let Some(lease) = store.provider_lease(&tenant, name, Utc::now(), LEASE_SECS).await? else {
            return Err(error::conflict(format!("a sync of provider {name} is under way; try again when it has finished")));
        };
        let mut rec = store.provider_get(&tenant, name).await?.ok_or_else(|| error::not_found(format!("provider {name} not found")))?;
        rec.lease_until = Some(lease);
        self.run_leased(&mut rec, opts).await?;
        Ok(rec)
    }

    /// Run a provider whose lease the caller holds; the lease is released at the end. How
    /// the sync ended is in `rec.state`; the error is that this outcome could not be saved.
    pub async fn run_leased(&self, rec: &mut ProviderRecord, opts: RunOptions) -> anyhow::Result<()> {
        match self.build(rec) {
            Ok(provider) => self.run_with(rec, provider.as_ref(), opts).await,
            Err(why) => {
                rec.state.started_at = Some(Utc::now());
                self.finish(rec, "error", Some(why), None, SyncCounts::default()).await
            }
        }
    }

    /// Whether the run may still write: its provider exists and carries the run's own lease,
    /// and its principal is enabled. Looked at before every change, because a pull and the
    /// changes before this one took time in which the provider can have been removed (its
    /// principal is disabled with it), the principal disabled, or the lease taken by another
    /// sync. The identity a run acts with was read at its start and would go on being
    /// accepted. `Err` is the status the run ends with, and why.
    async fn may_write(&self, run: &Run<'_>) -> Result<(), (&'static str, String)> {
        let rec = run.rec;
        match self.engine.store.provider_get(&rec.tenant, &rec.name).await {
            Ok(Some(now)) if now.lease_until == Some(run.lease) => {}
            Ok(Some(_)) => return Err(("error", format!("the lease on provider {} is no longer held by this sync: it stopped before writing more", rec.name))),
            Ok(None) => return Err(("error", format!("provider {} was removed while it was syncing: it stopped before writing more", rec.name))),
            Err(e) => return Err(("error", format!("the provider's row could not be read: {e:#}"))),
        }
        self.identity(rec).await.map(|_| ()).map_err(|why| ("disabled", why))
    }

    /// The identity a sync acts with: the provider's stored principal, as it is now.
    ///
    /// It carries `memory:erase` when deletions are propagated, which no API key of an agent
    /// can: the erasure of a subject whose object was deleted outside is this engine's to
    /// ask for, and the authorizer still confines it to the provider's own subjects.
    async fn identity(&self, rec: &ProviderRecord) -> Result<Identity, String> {
        let p: Principal = match self.engine.store.principal_get(&rec.principal_id).await {
            Ok(Some(p)) if p.tenant == rec.tenant => p,
            Ok(_) => return Err(format!("its principal {} does not exist", rec.principal_id)),
            Err(e) => return Err(format!("its principal could not be read: {e:#}")),
        };
        if p.disabled_at.is_some() {
            return Err(format!("its principal {} is disabled", p.id));
        }
        let mut scopes = vec![perm::READ.to_string(), perm::WRITE.to_string(), perm::FORGET.to_string()];
        if rec.config.propagate_deletions {
            scopes.push(perm::ERASE.to_string());
        }
        Ok(Identity { principal: p, user: None, scopes, key_id: None, expires_at: None, via: Via::Operator })
    }

    /// The sync itself, with any connector (tests and the governance suite pass their own).
    pub async fn run_with(&self, rec: &mut ProviderRecord, provider: &dyn ContextProvider, opts: RunOptions) -> anyhow::Result<()> {
        let started = Utc::now();
        rec.state.started_at = Some(started);
        let who = match self.identity(rec).await {
            Ok(w) => w,
            Err(why) => return self.finish(rec, "disabled", Some(why), None, SyncCounts::default()).await,
        };
        let d = provider.descriptor();
        if opts.full {
            rec.state.cursor = None;
        }
        let snapshot_rec = rec.clone();
        let mut run = Run {
            rec: &snapshot_rec,
            lease: held(rec),
            caller: self.engine.caller(who),
            objects: d.objects.iter().map(|o| (o.name, o.clone())).collect(),
            counts: SyncCounts::default(),
        };
        let mut cursor = rec.state.cursor.clone();
        let mut done = false;
        let mut failure: Option<(&'static str, String, Option<u64>)> = None;
        for _ in 0..opts.max_pages.max(1) {
            let page = match provider.pull(cursor.as_deref(), opts.page_size.max(1)).await {
                Ok(p) => p,
                Err(e) => {
                    failure = Some(match &e {
                        ProviderError::RateLimited { retry_after_secs } => ("rate_limited", e.to_string(), *retry_after_secs),
                        ProviderError::Unauthorized(_) => ("unauthorized", e.to_string(), None),
                        _ => ("error", e.to_string(), None),
                    });
                    break;
                }
            };
            run.counts.pages += 1;
            run.counts.pulled += page.changes.len() as u64;
            let mut applied = Ok(());
            for change in &page.changes {
                if let Err((status, why)) = self.may_write(&run).await {
                    failure = Some((status, why, None));
                    break;
                }
                applied = match change {
                    Change::Upsert(item) => self.upsert(&mut run, item).await,
                    Change::Delete(object) => self.delete(&mut run, object).await,
                };
                if applied.is_err() {
                    break;
                }
            }
            if let Err(e) = applied {
                failure = Some(("error", format!("{e:#}"), None));
            }
            // The page is not counted as done: the cursor stays before it, and applying it
            // again writes nothing twice.
            if failure.is_some() {
                break;
            }
            cursor = Some(page.next_cursor);
            rec.state.cursor = cursor.clone();
            // Saved page by page, with the lease renewed: a crash loses at most one page's work.
            // The store writes only for the holder of the lease: a run that lost its lease to
            // another stops here, and the page it applied is applied again by the other without
            // writing anything twice.
            match self.engine.store.provider_progress(&rec.tenant, &rec.name, &rec.state, rec.next_due_at, held(rec), false, LEASE_SECS).await {
                Ok(lease) => {
                    rec.lease_until = lease;
                    run.lease = held(rec);
                }
                Err(e) => {
                    failure = Some(("error", format!("the cursor could not be saved: {e:#}"), None));
                    break;
                }
            }
            if page.done {
                done = true;
                break;
            }
        }
        let mut blocked = None;
        if failure.is_none() && done && rec.config.propagate_deletions {
            let due = opts.reconcile
                || self.engine.cfg.providers.reconcile_interval_secs == 0
                || rec.state.reconciled_at.is_none_or(|t| (started - t).num_seconds() >= self.engine.cfg.providers.reconcile_interval_secs as i64);
            let compared: Vec<&ObjectType> = d.objects.iter().filter(|o| o.deletions == Deletions::Snapshot).collect();
            if due && !compared.is_empty() {
                for o in compared {
                    match self.reconcile(&mut run, provider, o, opts.allow_mass_delete).await {
                        Ok(None) => {}
                        Ok(Some(why)) => blocked = Some(why),
                        Err(e) => {
                            failure = Some(("error", format!("comparing the ids of {}: {e:#}", o.name), None));
                            break;
                        }
                    }
                }
                if failure.is_none() && blocked.is_none() {
                    rec.state.reconciled_at = Some(started);
                }
            }
        }
        let counts = run.counts;
        match (failure, blocked) {
            (Some((status, why, retry)), _) => self.finish(rec, status, Some(why), retry, counts).await,
            (None, Some(why)) => self.finish(rec, "blocked", Some(why), None, counts).await,
            (None, None) => self.finish(rec, if done { "ok" } else { "partial" }, None, None, counts).await,
        }
    }

    /// Close a run: the state, when the provider is due next, the lease released, and one
    /// `provider.sync` event when the run did or failed anything. An error when the state
    /// was not saved: the store still holds the state and the lease from before, and the
    /// caller must not take `rec` for what is stored.
    async fn finish(&self, rec: &mut ProviderRecord, status: &str, why: Option<String>, retry_after: Option<u64>, counts: SyncCounts) -> anyhow::Result<()> {
        let cfg = &self.engine.cfg.providers;
        let now = Utc::now();
        let interval = rec.config.interval_secs.unwrap_or(cfg.interval_secs).max(10);
        let failed = !matches!(status, "ok" | "partial");
        let st = &mut rec.state;
        st.status = status.to_string();
        // Kept short, and it never held a credential: provider errors are scrubbed where they
        // are made, and the others name identifiers only.
        st.error = why.map(|w| w.chars().take(500).collect());
        st.finished_at = Some(now);
        st.last = counts;
        st.total.add(&counts);
        if failed {
            st.failures = st.failures.saturating_add(1);
        } else {
            st.failures = 0;
        }
        if status == "ok" {
            st.last_ok_at = Some(now);
        }
        let wait = match status {
            "ok" => interval,
            // More pages are waiting: go on at once, other providers first.
            "partial" => 1,
            // A wrong credential or a disabled principal does not get better by itself.
            "unauthorized" | "disabled" | "blocked" => cfg.max_backoff_secs.max(interval),
            _ => {
                let backoff = (interval / 4).max(10).saturating_mul(1u64 << st.failures.saturating_sub(1).min(16));
                retry_after.unwrap_or(0).max(backoff).min(cfg.max_backoff_secs.max(10))
            }
        };
        rec.next_due_at = Some(now + chrono::Duration::seconds(wait as i64));
        let lease = held(rec);
        rec.lease_until = None;
        let saved = self.engine.store.provider_progress(&rec.tenant, &rec.name, &rec.state, rec.next_due_at, lease, true, LEASE_SECS).await;
        if let Err(e) = &saved {
            tracing::error!(provider = %rec.name, "the state of a sync could not be saved: {e:#}");
        }
        memhouse_core::metrics::inc("memhouse_provider_syncs_total", &[("kind", rec.kind.as_str()), ("status", status)], 1.0);
        if counts != SyncCounts::default() || failed {
            let detail = json!({ "provider": rec.name, "kind": rec.kind, "status": status, "error": rec.state.error, "counts": counts });
            if let Err(e) = self.engine.store.audit(&rec.principal_id, "provider.sync", &rec.tenant, None, None, detail).await {
                tracing::error!(provider = %rec.name, "the audit event of a sync could not be written: {e:#}");
            }
        }
        if failed {
            tracing::warn!(provider = %rec.name, status, "provider sync: {}", rec.state.error.as_deref().unwrap_or(""));
        }
        // The run itself may have ended well: what failed is recording it. Whoever asked for
        // the sync is told so, with how it ended, instead of being handed the record.
        saved.map(|_| ()).map_err(|e| {
            let ended = match &rec.state.error {
                Some(why) => format!("{status}: {why}"),
                None => status.to_string(),
            };
            e.context(format!("the sync of provider {} ended ({ended}) but its state could not be saved and its lease was not released", rec.name))
        })
    }

    /// Write rows of the id map as this run: only while its lease is held (the store looks
    /// in the same transaction), so a run that lost its provider or its lease cannot replace
    /// what the next one wrote, nor leave rows of a provider that is gone.
    async fn map_put(&self, run: &Run<'_>, rows: &[ExternalId]) -> anyhow::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.engine.store.external_ids_put_leased(rows, run.lease).await
    }

    fn subject(rec: &ProviderRecord, o: &ObjectRef) -> String {
        format!("{}{}:{}", rec.config.subject_prefix, o.object, o.id)
    }

    /// A row of the id map. `held` is what it holds now: its record, the fact's hash, its status.
    fn row(run: &Run<'_>, o: &ObjectRef, facet: &str, subject: &str, held: (Option<Uuid>, Option<String>, ExternalStatus), at: Option<DateTime<Utc>>) -> ExternalId {
        let (record_id, content_hash, status) = held;
        ExternalId {
            tenant: run.rec.tenant.clone(),
            provider: run.rec.name.clone(),
            object: o.object.clone(),
            external_id: o.id.clone(),
            facet: facet.to_string(),
            subject: subject.to_string(),
            record_id,
            content_hash,
            status,
            external_updated_at: at,
            synced_at: Utc::now(),
        }
    }

    /// Whether the object is gone for good here: its own row (facet "") is a tombstone.
    async fn tombstoned(&self, run: &Run<'_>, o: &ObjectRef) -> anyhow::Result<bool> {
        Ok(self.engine.store.external_ids_of(&run.rec.tenant, &run.rec.name, &o.object, &o.id).await?.iter().any(|r| r.facet.is_empty() && r.status.is_tombstone()))
    }

    /// The write of one fact. Its metadata names the fact and carries its hash: by them a
    /// record is known again as this fact in this state when the map row that should point
    /// to it was not written.
    fn write_of(run: &Run<'_>, item: &ExternalItem, f: &ExternalFact, subject: &str, hash: &str) -> RememberRequest {
        RememberRequest {
            subject: Some(subject.to_string()),
            content: f.content.clone(),
            kind: Some(f.kind),
            tags: f.tags.clone(),
            occurred_at: f.occurred_at,
            source: Some(source_label(&run.rec.name)),
            metadata: Some(
                json!({ "provider": { "name": run.rec.name, "kind": run.rec.kind, "object": item.object.object, "id": item.object.id, "facet": f.facet, "hash": hash } }),
            ),
            labels: run.rec.config.labels.clone(),
            structured: Self::structured_of(run, item, f),
            wait: true,
            ..Default::default()
        }
    }

    /// A property of an outside object is a structured record: `<kind>_<object>` with the
    /// object's id and the facet. The write gate tells structured records apart by these
    /// attributes, not by their wording, so "ticket 41 has the status open" is neither taken
    /// for a duplicate of the same sentence about ticket 42 nor for a new value of it.
    /// Something said (episodic) stays plain text.
    fn structured_of(run: &Run<'_>, item: &ExternalItem, f: &ExternalFact) -> Option<Structured> {
        if f.structured.is_some() || f.kind == MemoryKind::Episodic {
            return f.structured.clone();
        }
        Some(Structured { record_type: format!("{}_{}", run.rec.kind, item.object.object), attrs: json!({ "id": item.object.id, "facet": f.facet, "provider": run.rec.name }) })
    }

    /// The current version of a record that was superseded by something other than a sync
    /// (a correction made in the console): the head of its chain among the subject's
    /// committed records.
    async fn head_of(&self, tenant: &str, subject: &str, id: Uuid) -> anyhow::Result<Option<Memory>> {
        let committed = self.engine.list(Some(tenant.to_string()), Some(subject.to_string()), None, 1000, 0, true).await?;
        let next: HashMap<Uuid, &Memory> = committed.iter().filter_map(|m| m.supersedes.map(|s| (s, m))).collect();
        let mut at = id;
        let mut head = None;
        for _ in 0..64 {
            match next.get(&at) {
                Some(m) => {
                    at = m.id;
                    head = Some(*m);
                }
                None => break,
            }
        }
        Ok(head.filter(|m| m.status == MemoryStatus::Committed).cloned())
    }

    async fn upsert(&self, run: &mut Run<'_>, item: &ExternalItem) -> anyhow::Result<()> {
        let n = item.facts.len() as u64;
        let owner = item.owner.as_ref().unwrap_or(&item.object);
        if !run.objects.contains_key(item.object.object.as_str()) || !id_ok(&item.object.id) || !id_ok(&owner.id) || !run.objects.contains_key(owner.object.as_str()) {
            run.counts.skipped += 1;
            return Ok(());
        }
        let (tenant, provider) = (run.rec.tenant.clone(), run.rec.name.clone());
        let subject = Self::subject(run.rec, owner);
        let rows = self.engine.store.external_ids_of(&tenant, &provider, &item.object.object, &item.object.id).await?;
        // Deleted here, or its owner was: nothing of it is written again.
        if rows.iter().any(|r| r.facet.is_empty() && r.status.is_tombstone()) || (owner != &item.object && self.tombstoned(run, owner).await?) {
            run.counts.suppressed += n;
            return Ok(());
        }
        // An older state of the object than the one already applied (a replayed page).
        let newest = rows.iter().filter_map(|r| r.external_updated_at).max();
        if let (Some(have), Some(got)) = (newest, item.updated_at) {
            if got < have {
                run.counts.unchanged += n;
                return Ok(());
            }
        }
        let by_facet: BTreeMap<&str, &ExternalId> = rows.iter().map(|r| (r.facet.as_str(), r)).collect();
        // Rows of unchanged facts whose timestamp moved: no write of a record goes with them.
        let mut touched: Vec<ExternalId> = vec![];
        let mut seen: HashSet<&str> = HashSet::new();
        for f in &item.facts {
            if f.facet.is_empty() || f.content.trim().is_empty() || !seen.insert(f.facet.as_str()) {
                run.counts.skipped += 1;
                continue;
            }
            let hash = fact_hash(f);
            let old = by_facet.get(f.facet.as_str()).copied();
            if old.is_some_and(|o| o.status.is_tombstone()) {
                run.counts.suppressed += 1;
                continue;
            }
            // The object belongs to another owner than when the fact was written (a ticket
            // given to another contact): the fact has to leave the subject it is in, whether
            // its text changed or not. Erasing the new owner must take it, and erasing the
            // old one must not.
            let moved = old.filter(|o| o.subject != subject);
            if let Some(old) = old.filter(|_| moved.is_none()) {
                if old.content_hash.as_deref() == Some(hash.as_str()) {
                    run.counts.unchanged += 1;
                    if old.external_updated_at != item.updated_at {
                        touched.push(ExternalId { external_updated_at: item.updated_at, synced_at: Utc::now(), ..old.clone() });
                    }
                    continue;
                }
            }
            // The record the fact is held in now, if it can still be revised. A fact that
            // moved is not revised: a revision stays in its predecessor's subject.
            let mut revise = None;
            if let Some(id) = old.filter(|_| moved.is_none()).and_then(|o| o.record_id) {
                let current = match self.engine.get_record(&tenant, id).await? {
                    // Deleted here since (a forget, retention): the fact stays deleted.
                    None => {
                        run.counts.suppressed += 1;
                        self.map_put(run, &[Self::row(run, &item.object, &f.facet, &subject, (None, None, ExternalStatus::Erased), item.updated_at)]).await?;
                        continue;
                    }
                    Some(m) if m.status == MemoryStatus::Committed => Some(m),
                    Some(m) if m.status == MemoryStatus::Superseded => self.head_of(&tenant, &m.subject, id).await?,
                    // Never committed (quarantined, a candidate, rejected): there is nothing to supersede.
                    Some(_) => None,
                };
                if let Some(m) = current {
                    // This very state of the fact is already the current record: a sync before
                    // this one wrote it and stopped before the map said so (a later fact of the
                    // object failed, or the process ended). The map follows; revising again
                    // would add a second, identical version to the history.
                    if written_for(&m, &provider, &item.object, &f.facet) && m.metadata["provider"]["hash"] == json!(hash) {
                        run.counts.unchanged += 1;
                        self.map_put(run, &[Self::row(run, &item.object, &f.facet, &subject, (Some(m.id), Some(hash), ExternalStatus::Active), item.updated_at)]).await?;
                        continue;
                    }
                    revise = Some(m.id);
                }
            }
            let write = Self::write_of(run, item, f, &subject, &hash);
            let result = match revise {
                Some(id) => {
                    run.caller
                        .revise(ReviseRequest {
                            id,
                            content: write.content.clone(),
                            kind: write.kind,
                            tags: Some(write.tags.clone()),
                            labels: Some(write.labels.clone()),
                            occurred_at: write.occurred_at,
                            metadata: write.metadata.clone(),
                            structured: write.structured.clone(),
                            source: write.source.clone(),
                            wait: true,
                            ..Default::default()
                        })
                        .await
                }
                None => run.caller.remember(write).await,
            };
            let r = match result {
                Ok(r) => r,
                // Refused by the authorizer (and audited there as `access.denied`): this fact
                // is left out; the others are still tried.
                Err(e) if forbidden(&e) => {
                    run.counts.denied += 1;
                    continue;
                }
                Err(e) => return Err(e.context(format!("writing {} {} ({})", item.object.object, item.object.id, f.facet))),
            };
            let committed = r.status == MemoryStatus::Committed;
            let (record_id, status) = match (revise, committed) {
                (Some(_), true) => {
                    run.counts.superseded += 1;
                    (Some(r.id), ExternalStatus::Active)
                }
                // The new version was not committed (quarantined, or waiting for a reviewer):
                // the old one is still the current fact, and stays the one the map points to.
                (Some(old), false) => {
                    run.counts.not_committed += 1;
                    (Some(old), ExternalStatus::Pending)
                }
                (None, true) => {
                    run.counts.created += 1;
                    // The pipeline answered with a record that was there already. It is taken
                    // for this fact's only when it is this very fact written by this provider
                    // before (a provider removed and added again, a write whose map row was
                    // lost); a record of anyone else, or of another object, is not this
                    // fact's to revise or delete later.
                    let ours = !r.deduplicated || self.engine.get_record(&tenant, r.id).await?.is_some_and(|m| written_for(&m, &provider, &item.object, &f.facet));
                    (ours.then_some(r.id), ExternalStatus::Active)
                }
                (None, false) => {
                    run.counts.not_committed += 1;
                    (Some(r.id), ExternalStatus::Pending)
                }
            };
            // The fact stands in its new subject: now its record in the old one goes, as the
            // provider's own deletion. In this order a failure in between leaves the fact in
            // both subjects until the page is applied again (the write above is then found
            // as a duplicate and this deletion is made), never in neither.
            if let Some(id) = moved.and_then(|o| o.record_id).filter(|id| Some(*id) != record_id) {
                // Refused by the authorizer: the row keeps pointing at the old record, and
                // the move is tried again with the object's next change.
                if self.forget_record(run, id).await?.is_none() {
                    continue;
                }
            }
            // Written at once, not with the object's other rows: the fewer writes of records
            // the map does not know yet, the less a failure further on leaves to find again.
            self.map_put(run, &[Self::row(run, &item.object, &f.facet, &subject, (record_id, Some(hash), status), item.updated_at)]).await?;
        }
        // A fact the object had and has no more.
        if !item.partial {
            for old in rows.iter().filter(|r| !r.facet.is_empty() && !r.status.is_tombstone() && !seen.contains(r.facet.as_str())) {
                let status = match old.record_id {
                    Some(id) => match self.forget_record(run, id).await? {
                        Some(s) => s,
                        None => continue,
                    },
                    None => ExternalStatus::Deleted,
                };
                self.map_put(run, &[Self::row(run, &item.object, &old.facet, &old.subject, (None, None, status), item.updated_at)]).await?;
            }
        }
        self.map_put(run, &touched).await
    }

    /// Forget one record as the provider. `None` when the authorizer refused.
    async fn forget_record(&self, run: &mut Run<'_>, id: Uuid) -> anyhow::Result<Option<ExternalStatus>> {
        match run.caller.forget(ForgetRequest { id: Some(id), ..Default::default() }).await {
            Ok(r) if r.held > 0 && r.deleted == 0 => {
                run.counts.held += r.held;
                Ok(Some(ExternalStatus::Held))
            }
            Ok(r) => {
                run.counts.deleted += r.deleted;
                Ok(Some(ExternalStatus::Deleted))
            }
            // Already gone here.
            Err(e) if error::code_of(&e) == ErrorCode::NotFound => Ok(Some(ExternalStatus::Deleted)),
            Err(e) if forbidden(&e) => {
                run.counts.denied += 1;
                Ok(None)
            }
            Err(e) => Err(e.context(format!("deleting record {id}"))),
        }
    }

    /// An object deleted outside (TPL-07). One with a subject of its own has that subject
    /// erased, through the same `forget` an administrator would call; any other has its own
    /// records deleted. Either way a tombstone is left.
    async fn delete(&self, run: &mut Run<'_>, o: &ObjectRef) -> anyhow::Result<()> {
        let Some(kind) = run.objects.get(o.object.as_str()).cloned() else {
            run.counts.skipped += 1;
            return Ok(());
        };
        if !id_ok(&o.id) {
            run.counts.skipped += 1;
            return Ok(());
        }
        if !run.rec.config.propagate_deletions {
            return Ok(());
        }
        let tenant = run.rec.tenant.clone();
        let rows = self.engine.store.external_ids_of(&tenant, &run.rec.name, &o.object, &o.id).await?;
        let subject = match rows.first() {
            _ if kind.owns_subject => Self::subject(run.rec, o),
            Some(r) => r.subject.clone(),
            // Never seen here: there is nothing to delete, and no row is kept for it.
            None => return Ok(()),
        };
        // Never seen here, and nothing is held in its subject either (a ticket of it could
        // have been written there before the object itself came by).
        if rows.is_empty() && self.engine.store.forget_count(&tenant, ForgetScope::Subject, &subject).await? == 0 {
            return Ok(());
        }
        if let Some(t) = rows.iter().find(|r| r.facet.is_empty() && r.status.is_tombstone()) {
            // Kept back by a legal hold last time: once the hold is released the deletion
            // request is carried out (GOV-09), and the map follows.
            if t.status == ExternalStatus::Held && kind.owns_subject && self.engine.store.forget_count(&tenant, ForgetScope::Subject, &subject).await? == 0 {
                // The object's row and the rows of its facts were kept back together, and
                // nothing of the subject is left: none of them is held any more.
                let done: Vec<ExternalId> =
                    rows.iter().filter(|r| r.status == ExternalStatus::Held).map(|r| ExternalId { status: ExternalStatus::Deleted, synced_at: Utc::now(), ..r.clone() }).collect();
                self.map_put(run, &done).await?;
            }
            return Ok(());
        }
        let status = if kind.owns_subject {
            match run.caller.forget(ForgetRequest { subject: Some(subject.clone()), ..Default::default() }).await {
                Ok(r) => {
                    run.counts.erased += 1;
                    run.counts.deleted += r.deleted;
                    run.counts.held += r.held;
                    if r.held > 0 {
                        ExternalStatus::Held
                    } else {
                        ExternalStatus::Deleted
                    }
                }
                Err(e) if forbidden(&e) => {
                    run.counts.denied += 1;
                    return Ok(());
                }
                Err(e) => return Err(e.context(format!("erasing the subject of {} {}", o.object, o.id))),
            }
        } else {
            let mut status = ExternalStatus::Deleted;
            for id in rows.iter().filter(|r| !r.status.is_tombstone()).filter_map(|r| r.record_id) {
                match self.forget_record(run, id).await? {
                    Some(ExternalStatus::Held) => status = ExternalStatus::Held,
                    Some(_) => {}
                    None => return Ok(()),
                }
            }
            status
        };
        // Every row of the object becomes a tombstone, and one stands for the object itself.
        let mut out: Vec<ExternalId> =
            rows.iter().filter(|r| !r.facet.is_empty()).map(|r| Self::row(run, o, &r.facet, &r.subject, (None, None, status), r.external_updated_at)).collect();
        out.push(Self::row(run, o, "", &subject, (None, None, status), None));
        self.map_put(run, &out).await
    }

    /// Deletions the API does not report: every mapped object whose id is no longer listed
    /// outside is deleted. `Some(reason)` when the comparison was refused because it would
    /// delete too large a share (an incomplete listing must not erase an account).
    async fn reconcile(&self, run: &mut Run<'_>, provider: &dyn ContextProvider, o: &ObjectType, allow_mass_delete: bool) -> anyhow::Result<Option<String>> {
        let mut outside: HashSet<String> = HashSet::new();
        let mut cursor: Option<String> = None;
        let mut complete = false;
        for _ in 0..SNAPSHOT_PAGES {
            let page = provider.snapshot(o.name, cursor.as_deref()).await.map_err(|e| anyhow::anyhow!("{e}"))?;
            outside.extend(page.ids);
            match page.next_cursor {
                Some(c) => cursor = Some(c),
                None => {
                    complete = true;
                    break;
                }
            }
        }
        anyhow::ensure!(complete, "the listing did not end within {SNAPSHOT_PAGES} pages; nothing was deleted");
        let (tenant, name) = (run.rec.tenant.clone(), run.rec.name.clone());
        let mut mapped: Vec<String> = vec![];
        loop {
            let page = self.engine.store.external_objects(&tenant, &name, o.name, mapped.last().map(String::as_str), 1000).await?;
            if page.is_empty() {
                break;
            }
            mapped.extend(page);
        }
        let missing: Vec<&String> = mapped.iter().filter(|id| !outside.contains(*id)).collect();
        let allowed = ((mapped.len() as f32 * self.engine.cfg.providers.max_delete_fraction).ceil() as usize).max(1);
        if missing.len() > allowed && !allow_mass_delete {
            let why = format!(
                "{} of {} mapped {} objects are no longer listed by the outside system, more than the {} that [providers] max_delete_fraction allows in one comparison: nothing was deleted. If the deletions are real, run `memhouse provider sync {name} --allow-deletions`",
                missing.len(),
                mapped.len(),
                o.name,
                allowed
            );
            let detail = json!({ "provider": name, "object": o.name, "missing": missing.len(), "mapped": mapped.len(), "allowed": allowed });
            self.engine.store.audit(&run.rec.principal_id, "provider.reconcile_refused", &tenant, None, None, detail).await?;
            return Ok(Some(why));
        }
        for id in missing {
            // Listing the ids took time, as a pull does: each deletion is made only while
            // the provider is still there, the lease this run's and the principal enabled.
            self.may_write(run).await.map_err(|(_, why)| anyhow::anyhow!(why))?;
            self.delete(run, &ObjectRef::new(o.name, id.clone())).await?;
        }
        Ok(None)
    }
}

/// Scheduled syncs as a job of the [`memhouse_core::intake::JobRunner`]: each unit of work
/// takes the provider that is due first, under a lease, and runs it for a bounded number of
/// pages. Failures back off through the provider's own `next_due_at`, so a provider that is
/// rate limited does not hold the others back.
pub struct SyncJob {
    syncer: Syncer,
    /// The store is asked for due providers at most this often.
    poll: std::time::Duration,
    last_poll: std::sync::Mutex<Option<std::time::Instant>>,
}

impl SyncJob {
    pub fn new(syncer: Syncer) -> SyncJob {
        SyncJob { syncer, poll: std::time::Duration::from_secs(5), last_poll: std::sync::Mutex::new(None) }
    }

    pub fn with_poll(mut self, poll: std::time::Duration) -> SyncJob {
        self.poll = poll;
        self
    }
}

#[async_trait::async_trait]
impl memhouse_core::intake::Job for SyncJob {
    fn name(&self) -> &'static str {
        "provider-sync"
    }

    async fn run_once(&self) -> anyhow::Result<bool> {
        let engine = &self.syncer.engine;
        if !engine.cfg.providers.enabled {
            return Ok(false);
        }
        {
            let mut last = self.last_poll.lock().expect("poll lock");
            if last.is_some_and(|t| t.elapsed() < self.poll) {
                return Ok(false);
            }
            *last = Some(std::time::Instant::now());
        }
        let Some(mut rec) = engine.store.provider_claim_due(Utc::now(), LEASE_SECS).await? else { return Ok(false) };
        // Something was due: look again at once afterwards.
        *self.last_poll.lock().expect("poll lock") = None;
        // An outcome that could not be saved is this job's error: the runner logs it and
        // waits before the next unit of work.
        self.syncer.run_leased(&mut rec, RunOptions::of(&engine.cfg.providers)).await?;
        Ok(true)
    }
}

/// Start the scheduled syncs on a runner; none when `[providers]` turns them off.
pub fn spawn(engine: &Engine, runner: &dyn memhouse_core::intake::JobRunner) -> anyhow::Result<Vec<tokio::task::JoinHandle<()>>> {
    let cfg = &engine.cfg.providers;
    if !cfg.enabled || cfg.workers == 0 {
        return Ok(vec![]);
    }
    Ok(runner.spawn(Arc::new(SyncJob::new(Syncer::new(engine.clone())?)), cfg.workers))
}

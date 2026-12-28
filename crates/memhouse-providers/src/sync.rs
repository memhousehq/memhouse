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
//! A sync holds its provider's lease. Before each write of a record (a remember, a revision,
//! a deletion) it looks whether the provider still exists, the lease is still its own and the
//! principal is still enabled, acts with the principal as it is stored at that moment, and
//! renews a lease that has less than half its time left; every write to the map is refused
//! by the store once the lease is not held. A provider that was removed, a principal that
//! was disabled or narrowed, or a sync that another took over from, stops there.
//!
//! What that leaves, because a record's write is the pipeline's own transaction and knows
//! nothing of providers: the one write that is under way when the provider is removed, its
//! principal disabled or its lease lost is still made (a removal keeps what a provider wrote
//! in any case; a single write that takes longer than the whole lease is the only way to
//! lose a lease that was just renewed).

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
/// How often one page of a listing of ids is asked for again after a rate limit, and the
/// longest wait that is sat out for it: a longer one, or one more refusal, ends the sync
/// `rate_limited` and the listing starts over at the next. The wait when the API names none.
const SNAPSHOT_RETRIES: usize = 3;
const SNAPSHOT_WAIT_SECS: u64 = 30;
const SNAPSHOT_DEFAULT_WAIT_SECS: u64 = 2;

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
    /// A lease with fewer seconds left than this is renewed before a write.
    renew_below_secs: u64,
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

/// The end of the facet of the map row that stands for the copy of a fact in the subject it
/// is moving to (`status~moving` beside `status`). See `Syncer::move_fact`.
const MOVING: &str = "~moving";

fn moving(facet: &str) -> String {
    format!("{facet}{MOVING}")
}

/// Whether a record is the one this provider wrote for this fact of this object.
fn written_for(m: &Memory, provider: &str, o: &ObjectRef, facet: &str) -> bool {
    let p = &m.metadata["provider"];
    m.source == source_label(provider) && p["object"] == json!(o.object) && p["id"] == json!(o.id) && p["facet"] == json!(facet)
}

/// Whether the record says of itself that it holds this fact of this object for this provider
/// (`metadata.provider`), whoever wrote this version of it. A correction made in the console
/// keeps what the record says of itself and has another source (`api`), so a deletion goes by
/// this and not by [`written_for`]: every version of a fact goes, also one that was not
/// written by a sync.
fn holds_fact(m: &Memory, provider: &str, o: &ObjectRef, facet: &str) -> bool {
    let p = &m.metadata["provider"];
    p["name"] == json!(provider) && p["object"] == json!(o.object) && p["id"] == json!(o.id) && p["facet"] == json!(facet)
}

/// How many of `mapped` objects one comparison of ids may delete. Rounded down: the share is
/// a limit, and 20% of six objects is one object, not two. One object can always go, or a
/// provider with few objects could never lose any.
fn allowed_deletions(mapped: usize, max_fraction: f32) -> usize {
    // In whole numbers, from the decimal text of the share: 0.29 of a hundred is 29, where the
    // product of two binary fractions is a hair under it and would round down to 28.
    let text = format!("{}", max_fraction.clamp(0.0, 1.0));
    let (whole, decimals) = text.split_once('.').unwrap_or((&text, ""));
    // A share with more decimals than a whole number holds (1e-40) is a share of nothing: the
    // one object that can always go.
    let (Ok(digits), Some(scale)) = (format!("{whole}{decimals}").parse::<u128>(), 10u128.checked_pow(decimals.len() as u32)) else { return 1 };
    ((mapped as u128).saturating_mul(digits) / scale).clamp(1, mapped.max(1) as u128) as usize
}

/// Why a run stops before a write: the status it ends with, and the reason.
#[derive(Debug)]
struct Stop(&'static str, String);

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}

impl std::error::Error for Stop {}

/// One run's working state.
struct Run<'a> {
    rec: &'a ProviderRecord,
    /// The lease as it is now (renewed with every page, and before a write when it runs
    /// short): what the map is written under.
    lease: DateTime<Utc>,
    /// The state and the due time as they were last saved: what a renewal between two pages
    /// writes again, so that it moves the lease and nothing else.
    saved: (SyncState, Option<DateTime<Utc>>),
    caller: Caller,
    objects: HashMap<&'static str, ObjectType>,
    counts: SyncCounts,
}

impl Syncer {
    /// A syncer on the network, reading credentials from the process's environment.
    pub fn new(engine: Engine) -> anyhow::Result<Syncer> {
        let http = Arc::new(ReqwestClient::new(engine.cfg.providers.http_timeout_secs)?);
        Ok(Syncer { engine, http, env: Arc::new(|name| std::env::var(name).ok().filter(|v| !v.is_empty())), renew_below_secs: LEASE_SECS / 2 })
    }

    /// Renew a lease before a write when it has fewer seconds left than this (half a lease
    /// unless set). For tests: a store never gives a lease that ends before one it gave
    /// earlier, so a test cannot wait for, or ask for, a lease that is nearly over.
    pub fn with_renewal_below(mut self, secs: u64) -> Syncer {
        self.renew_below_secs = secs;
        self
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
        let known = crate::selectable(&d);
        if let Some(unknown) = config.objects.iter().find(|o| !known.contains(&o.as_str())) {
            return Err(error::invalid(format!("{} has no object type {unknown:?} (known: {})", req.kind, known.join(", "))));
        }
        config.objects.sort();
        config.objects.dedup();
        let existing = self.engine.store.provider_get(&tenant, &req.name).await?;
        self.add_as_seen(&tenant, &req.name, &req.kind, config, existing, by).await
    }

    /// The writes of [`Syncer::add`], given what it saw of the provider (`existing`), which
    /// may be out of date by the time they are made (two adds at once, an administrator at
    /// work in between). So the order is:
    ///
    /// 1. The provider's row, first. The store decides in that one statement whether this
    ///    call created the provider, changed one that exists, or is refused (another kind or
    ///    subject prefix). A refused call has written nothing: the principal is not touched.
    /// 2. Then the principal's grant, from the row as it is stored.
    /// 3. A disabled principal is enabled only when this call created the provider (removing
    ///    a provider disables its principal; adding it anew enables it again). A principal an
    ///    administrator disabled while the provider exists stays disabled, whatever this
    ///    call saw.
    /// 4. Last, a provider that has no due time is made due. A new provider is stored
    ///    without one, so the scheduler does not take it before its principal is usable.
    ///
    /// What is left between 1 and 4: a sync of a new provider started by hand in that instant
    /// finds no usable principal, ends `disabled` and is due again after the long wait; it
    /// writes nothing.
    async fn add_as_seen(&self, tenant: &str, name: &str, kind: &str, config: ProviderConfig, existing: Option<ProviderRecord>, by: &str) -> anyhow::Result<ProviderRecord> {
        // The commitments that name this provider's objects mean the account it is connected
        // to: another account's ticket 12 must not fulfil them (TR-TPL-05). The credential is
        // another matter, and is changed in place.
        let settles = crate::descriptor(kind).is_some_and(|d| d.objects.iter().any(|o| o.settles));
        if let Some(e) = &existing {
            if e.kind != kind {
                return Err(error::conflict(format!("provider {name} exists and is a {} provider; remove it first to make it a {kind} one", e.kind)));
            }
            if e.config.subject_prefix != config.subject_prefix {
                return Err(error::conflict(format!(
                    "provider {name} maps its objects to subjects under {:?}; the prefix can't be changed while its id map exists (remove the provider first)",
                    e.config.subject_prefix
                )));
            }
            if settles && e.config.base_url != config.base_url {
                return Err(error::conflict(format!(
                    "provider {name} is connected to {}; commitments are settled by its objects, so it can't be pointed at another account: remove the provider first",
                    e.config.base_url.as_deref().unwrap_or("its default URL")
                )));
            }
        }
        let store = &self.engine.store;
        // A principal's id is unique across tenants, and a provider's principal is named after
        // the provider: when another tenant has a principal of that id, the grant below would
        // be refused, after the row was stored. Looked at first, so that a refused add leaves
        // no row and no audit event. (A look, then a write: a principal of that id made by
        // another tenant in between still leaves a row, which a later `add` or `remove` of
        // this provider deals with.)
        if store.principal_get(&principal_id(name)).await?.is_some_and(|p| p.tenant != tenant) {
            return Err(error::conflict(format!("the id {} is taken: choose another name for this provider (--name)", principal_id(name))));
        }
        // As the stores keep it (microseconds): the row this call would create is known again
        // by its time of creation.
        let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap_or_else(Utc::now);
        // The row of a new provider. Of one that exists the store takes the configuration and
        // the principal from it and nothing else: its cursor, its schedule and its lease may be
        // changing under a sync right now, and are not this call's to write.
        let new = ProviderRecord {
            tenant: tenant.to_string(),
            name: name.to_string(),
            kind: kind.to_string(),
            principal_id: principal_id(name),
            config,
            enabled: true,
            state: SyncState { status: "never".into(), ..Default::default() },
            next_due_at: None,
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
        let audit = AuditEntry { actor: by.into(), action: "provider.add".into(), subject: None, memory_id: None, detail };
        let rec = store.provider_configure(&new, settles, &audit).await?;
        let created = existing.is_none() && rec.created_at == new.created_at;
        let grant = memhouse_core::admin::PrincipalRequest {
            name: Some(format!("Context provider {} ({})", rec.name, rec.kind)),
            subjects: vec![format!("{}*", rec.config.subject_prefix)],
            can_commit: true,
            ..Default::default()
        };
        // A limit that is the engine's, not this call's: `principal_put` reads the principal,
        // changes the grant and writes the whole principal back, for every caller. A disable
        // that lands between its read and its write is written over. What narrows it here: the
        // grant is only made once the store accepted the row, and a sync reads the principal
        // again before each record it writes.
        let p = self.engine.principal_put(tenant, &rec.principal_id, &grant, by).await?;
        if created && p.disabled_at.is_some() {
            self.engine.principal_set_disabled(tenant, &rec.principal_id, false, by).await?;
        }
        // Due now, when the provider has no due time (one that has keeps it). Written as a
        // sync writes its schedule, under a lease taken for the one write and a second long,
        // so that a write that failed can be tried again at once.
        if rec.enabled && rec.next_due_at.is_none() {
            if let Some(lease) = store.provider_lease(tenant, name, Utc::now(), 1).await? {
                let at = store.provider_get(tenant, name).await?.ok_or_else(|| error::not_found(format!("provider {name} was removed while it was added")))?;
                store.provider_progress(tenant, name, &at.state, Some(at.next_due_at.unwrap_or(now)), lease, true, 1).await?;
            }
        }
        let rec = store.provider_get(tenant, name).await?.ok_or_else(|| error::not_found(format!("provider {name} was removed while it was added")))?;
        // Not an answer of success for a provider the scheduler would never take: the lease
        // was not free (a sync of it is under way and sets the due time when it ends, or an
        // earlier try stopped in the middle), so the same `add` is to be made again.
        if rec.enabled && rec.next_due_at.is_none() {
            return Err(error::conflict(format!(
                "provider {name} is stored but not scheduled yet (a sync of it holds its lease): run the same `memhouse provider add` again in a moment"
            )));
        }
        Ok(rec)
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
        // The principal first, the row after. Should the second step fail, the provider is
        // still there with a principal that cannot write, and the removal can be run again;
        // the other way round the row would be gone, a second run would find nothing to
        // remove, and the principal would stay enabled.
        if self.engine.store.principal_get(&rec.principal_id).await?.is_some_and(|p| p.tenant == tenant && p.disabled_at.is_none()) {
            self.engine.principal_set_disabled(&tenant, &rec.principal_id, true, by).await?;
        }
        self.engine.store.provider_delete(&tenant, name, &audit).await
    }

    /// Remove a provider that no sync is running, for a removal that goes on to delete what
    /// the provider wrote: the provider's lease is taken first, as a sync takes it, so no
    /// sync is between its check and its write when the row goes, and none can start. While
    /// a sync holds the lease this is refused (a conflict) and nothing is changed.
    ///
    /// [`Syncer::remove`] does not wait: it is how a sync under way is stopped, and the one
    /// write that sync has begun is still made (the module's note on what a lease leaves).
    /// Deleting by the source label right after it could miss that write; after this it
    /// cannot, short of a sync that lost its lease while one write of it was stalled for
    /// longer than the whole lease.
    pub async fn remove_idle(&self, tenant: Option<String>, name: &str, by: &str) -> anyhow::Result<bool> {
        let tenant = self.tenant(&tenant);
        let store = &self.engine.store;
        if store.provider_get(&tenant, name).await?.is_none() {
            return Ok(false);
        }
        let Some(lease) = store.provider_lease(&tenant, name, Utc::now(), LEASE_SECS).await? else {
            return Err(error::conflict(format!("a sync of provider {name} is under way; try again when it has finished")));
        };
        let removed = self.remove(Some(tenant.clone()), name, by).await;
        if !matches!(removed, Ok(true)) {
            // Not removed after all: the lease is given back, or the provider would not be
            // synced until it ran out. The row as it is now, so nothing else of it changes.
            if let Ok(Some(rec)) = store.provider_get(&tenant, name).await {
                let _ = store.provider_progress(&tenant, name, &rec.state, rec.next_due_at, lease, true, LEASE_SECS).await;
            }
        }
        removed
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
        // A value too short to be cut from an echoed error is not used at all (GOV-13).
        if secret.len() < memhouse_core::provider::MIN_SECRET_LEN {
            return Err(format!("the environment variable {name} holds fewer than {} characters: that is not this provider's credential", memhouse_core::provider::MIN_SECRET_LEN));
        }
        crate::build(&rec.kind, &rec.config, Secret::new(secret), self.http.clone()).map_err(|e| format!("{e:#}"))
    }

    /// Sync one provider now: take its lease, run, release. Refused while another sync of it
    /// is under way. The record returned is the provider's row as it is stored after the
    /// run, read back (what an administrator changed meanwhile is in it): when the state could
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
        // Not the copy the run worked on: that one still says what was stored when the run
        // began for everything the run does not write (`enabled`, the configuration).
        store.provider_get(&tenant, name).await?.ok_or_else(|| error::not_found(format!("provider {name} was removed when its sync had just ended")))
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
    /// and its principal is enabled. The answer is the identity to write with: the principal
    /// as it is stored now. `Err` is the status the run ends with, and why.
    async fn may_write(&self, run: &Run<'_>) -> Result<Identity, (&'static str, String)> {
        let rec = run.rec;
        match self.engine.store.provider_get(&rec.tenant, &rec.name).await {
            Ok(Some(now)) if now.lease_until == Some(run.lease) => {}
            Ok(Some(_)) => return Err(("error", format!("the lease on provider {} is no longer held by this sync: it stopped before writing more", rec.name))),
            Ok(None) => return Err(("error", format!("provider {} was removed while it was syncing: it stopped before writing more", rec.name))),
            Err(e) => return Err(("error", format!("the provider's row could not be read: {e:#}"))),
        }
        self.identity(rec).await.map_err(|why| ("disabled", why))
    }

    /// Called right before each write of a record (a remember, a revision, a deletion): the
    /// pull, and every write before this one, took time in which the provider can have been
    /// removed, its principal disabled or narrowed, or the lease taken by another sync.
    ///
    /// - The provider's row and its principal are read again, and the write is made as the
    ///   principal that is stored now, not as the one the run began with: the authorizer
    ///   decides on today's subjects, and a disabled principal writes nothing more.
    /// - A lease with less than half its time left is renewed first; a renewal the store
    ///   refuses stops the run. So a write starts with at least half a lease ahead of it, and
    ///   another sync can only take the provider over if that one write outlasts it.
    ///
    /// This is a look before the write, not a lock around it: the write itself is the
    /// pipeline's transaction. What can still happen is that the one write under way is
    /// made although the provider was removed or its principal disabled in that instant.
    async fn guard(&self, run: &mut Run<'_>) -> anyhow::Result<()> {
        let who = self.may_write(run).await.map_err(|(status, why)| Stop(status, why))?;
        if (run.lease - Utc::now()).num_seconds() < self.renew_below_secs as i64 {
            let rec = run.rec;
            match self.engine.store.provider_progress(&rec.tenant, &rec.name, &run.saved.0, run.saved.1, run.lease, false, LEASE_SECS).await {
                Ok(Some(lease)) => run.lease = lease,
                Ok(None) => return Err(Stop("error", format!("the lease on provider {} was not renewed: it stopped before writing more", rec.name)).into()),
                Err(e) => return Err(Stop("error", format!("the lease on provider {} could not be renewed before a write, so nothing more was written: {e:#}", rec.name)).into()),
            }
        }
        run.caller = self.engine.caller(who);
        Ok(())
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
        // As it is stored, before this run changes its own copy: what a renewal of the lease
        // writes again until a page is saved. A full sync that renews its lease before its
        // first page must not store "no cursor" in passing; if it stopped there, the next
        // sync would start from the beginning for no reason.
        let stored = (rec.state.clone(), rec.next_due_at);
        rec.state.started_at = Some(started);
        let who = match self.identity(rec).await {
            Ok(w) => w,
            Err(why) => return self.finish(rec, "disabled", Some(why), None, SyncCounts::default()).await,
        };
        let d = provider.descriptor();
        let snapshot_rec = rec.clone();
        let mut run = Run {
            rec: &snapshot_rec,
            lease: held(rec),
            saved: stored,
            caller: self.engine.caller(who),
            objects: d.objects.iter().map(|o| (o.name, o.clone())).collect(),
            counts: SyncCounts::default(),
        };
        // A full sync pulls from the beginning; the stored cursor is replaced by the first
        // page that is applied, not before.
        let mut cursor = if opts.full { None } else { rec.state.cursor.clone() };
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
                applied = match change {
                    Change::Upsert(item) => self.upsert(&mut run, item).await,
                    Change::Delete(object) => self.delete(&mut run, object).await,
                };
                if applied.is_err() {
                    break;
                }
            }
            if let Err(e) = applied {
                failure = Some(match e.downcast_ref::<Stop>() {
                    Some(Stop(status, why)) => (*status, why.clone(), None),
                    None => ("error", format!("{e:#}"), None),
                });
            }
            // The lease may have been renewed while the page was applied.
            rec.lease_until = Some(run.lease);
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
                    run.saved = (rec.state.clone(), rec.next_due_at);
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
            // `--allow-deletions` answers a blocked comparison, which leaves `reconciled_at` as
            // it was: the retry compares again whatever the interval says.
            let due = opts.reconcile
                || opts.allow_mass_delete
                || self.engine.cfg.providers.reconcile_interval_secs == 0
                || rec.state.reconciled_at.is_none_or(|t| (started - t).num_seconds() >= self.engine.cfg.providers.reconcile_interval_secs as i64);
            let compared: Vec<&ObjectType> = d.objects.iter().filter(|o| o.deletions == Deletions::Snapshot).collect();
            if due && !compared.is_empty() {
                for o in compared {
                    match self.reconcile(&mut run, provider, o, opts.allow_mass_delete).await {
                        Ok(None) => {}
                        Ok(Some(why)) => blocked = Some(why),
                        Err(e) => {
                            // As for a pull: a rate limit waits as long as the API said, and a
                            // refused credential is not tried again every few minutes.
                            let what = format!("comparing the ids of {}: {e:#}", o.name);
                            failure = Some(match (e.downcast_ref::<ProviderError>(), e.downcast_ref::<Stop>()) {
                                (Some(ProviderError::RateLimited { retry_after_secs }), _) => ("rate_limited", what, *retry_after_secs),
                                (Some(ProviderError::Unauthorized(_)), _) => ("unauthorized", what, None),
                                (_, Some(Stop(status, why))) => (*status, why.clone(), None),
                                _ => ("error", what, None),
                            });
                            break;
                        }
                    }
                }
                if failure.is_none() && blocked.is_none() {
                    rec.state.reconciled_at = Some(started);
                }
            }
        }
        // Rows a legal hold kept back, whose hold is gone since.
        if failure.is_none() && done && rec.config.propagate_deletions {
            if let Err(e) = self.settle_held(&run).await {
                failure = Some(("error", format!("bringing the id map up to date after a legal hold: {e:#}"), None));
            }
        }
        // The lease as the run holds it now: it may have been renewed before a write.
        rec.lease_until = Some(run.lease);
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
        let newest = rows.iter().filter_map(|r| r.external_updated_at).max();
        let older = matches!((newest, item.updated_at), (Some(have), Some(got)) if got < have);
        // Deleted here, or its owner was: nothing of it is written again.
        if rows.iter().any(|r| r.facet.is_empty() && r.status.is_tombstone()) || (owner != &item.object && self.tombstoned(run, owner).await?) {
            run.counts.suppressed += n;
            if older {
                return Ok(());
            }
            // The rows it has say how new the last state was that is applied below, so an
            // older one that is pulled again settles nothing.
            let seen: Vec<ExternalId> = rows.iter().map(|r| ExternalId { external_updated_at: item.updated_at.or(r.external_updated_at), ..r.clone() }).collect();
            self.map_put(run, &seen).await?;
            // What was promised about it may be kept elsewhere, and is done all the same
            // (TR-TPL-05). A settlement writes no fact of the object, only that it is done.
            return self.settle(run, &item.object, &subject, item.settles, None).await;
        }
        // An older state of the object than the one already applied (a replayed page).
        if older {
            run.counts.unchanged += n;
            return Ok(());
        }
        let by_facet: BTreeMap<&str, &ExternalId> = rows.iter().map(|r| (r.facet.as_str(), r)).collect();
        // Rows of unchanged facts whose timestamp moved: no write of a record goes with them.
        let mut touched: Vec<ExternalId> = vec![];
        let mut seen: HashSet<&str> = HashSet::new();
        for f in &item.facts {
            // A facet that ends like the engine's own rows for a move under way is not a
            // provider's to use.
            if f.facet.is_empty() || f.facet.ends_with(MOVING) || f.content.trim().is_empty() || !seen.insert(f.facet.as_str()) {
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
            let copy = by_facet.get(moving(&f.facet).as_str()).copied();
            if let Some(from) = old.filter(|o| o.subject != subject) {
                let done = self.move_fact(run, item, f, (from, copy), &subject, &hash).await?;
                self.map_put(run, &done).await?;
                continue;
            }
            // Not moving (any more: the object is back with the owner its fact is held with):
            // a copy begun in another subject is not the fact's, and goes.
            if let Some(c) = copy.filter(|c| !c.status.is_tombstone()) {
                self.abandon_copy(run, &item.object, c).await?;
            }
            if let Some(old) = old {
                if old.content_hash.as_deref() == Some(hash.as_str()) {
                    run.counts.unchanged += 1;
                    if old.external_updated_at != item.updated_at {
                        touched.push(ExternalId { external_updated_at: item.updated_at, synced_at: Utc::now(), ..old.clone() });
                    }
                    continue;
                }
            }
            // The record the fact is held in now, if it can still be revised.
            let mut revise = None;
            if let Some(id) = old.and_then(|o| o.record_id) {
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
            self.guard(run).await?;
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
            // Written at once, not with the object's other rows: the fewer writes of records
            // the map does not know yet, the less a failure further on leaves to find again.
            self.map_put(run, &[Self::row(run, &item.object, &f.facet, &subject, (record_id, Some(hash), status), item.updated_at)]).await?;
        }
        // A fact the object had and has no more.
        if !item.partial {
            // (The copy of a fact that is moving goes with its fact.)
            for old in rows.iter().filter(|r| !r.facet.is_empty() && !r.status.is_tombstone() && !seen.contains(r.facet.strip_suffix(MOVING).unwrap_or(&r.facet))) {
                let status = match old.record_id {
                    Some(id) => match self.forget_record(run, id, old).await? {
                        Some(s) => s,
                        None => continue,
                    },
                    None => ExternalStatus::Deleted,
                };
                self.map_put(run, &[Self::row(run, &item.object, &old.facet, &old.subject, (None, None, status), item.updated_at)]).await?;
            }
        }
        self.map_put(run, &touched).await?;
        // After the object's facts: what its state settles (TR-TPL-05).
        self.settle(run, &item.object, &subject, item.settles, None).await
    }

    /// What the state of an outside object means for the commitments that name it
    /// (TR-TPL-05): fulfilled, cancelled, or, for one that is open again after it fulfilled
    /// something, a note. Only for a type its provider declares as settling: a settlement
    /// that comes with any other type is left out and counted as skipped.
    ///
    /// The change is the provider's own, like every write of a sync: made through
    /// [`Caller`] as its principal as it is stored now, so a commitment in a subject that
    /// principal may not use is refused by the authorizer, audited there and left as it is;
    /// and written in one store transaction that looks at the lease this run holds, so a
    /// run that lost its provider or its lease settles nothing.
    async fn settle(&self, run: &mut Run<'_>, o: &ObjectRef, home: &str, settlement: Option<Settlement>, reason: Option<&str>) -> anyhow::Result<()> {
        let Some(kind) = run.objects.get(o.object.as_str()).cloned() else { return Ok(()) };
        if !kind.settles {
            if settlement.is_some() {
                run.counts.skipped += 1;
            }
            return Ok(());
        }
        let req = memhouse_core::commitment::SettleRequest {
            reference: memhouse_core::commitment::CommitmentRef::new(&run.rec.name, &o.object, &o.id),
            own_subject: kind.owns_subject.then(|| Self::subject(run.rec, o)),
            home_subject: home.to_string(),
            settlement,
            reason: reason.map(String::from),
            // A `ref` names the provider by its name, and a name can be given to another
            // account once its provider was removed: ticket 12 there is not the ticket 12 that
            // was promised about. What was promised before this provider was added is left alone.
            since: Some(run.rec.created_at),
        };
        // A read first: most objects settle nothing, and then nothing is written or guarded.
        let linked = run.caller.commitments_linked(&req).await?;
        if linked.is_empty() {
            return Ok(());
        }
        self.guard(run).await?;
        let fence = memhouse_core::commitment::ProviderFence { provider: run.rec.name.clone(), lease: run.lease };
        let mut report = memhouse_core::commitment::SettleReport::default();
        let settled = run.caller.commitments_settle_into(&req, linked, Some(&fence), &mut report).await;
        // Counted first: what was settled before a failure is settled, and no later sync finds
        // it open to count it again.
        run.counts.settled += report.changed();
        run.counts.denied += report.refused;
        match settled {
            Ok(()) => Ok(()),
            // The store found the lease gone in the transaction that would have written.
            Err(e) if error::code_of(&e) == ErrorCode::Conflict => {
                Err(Stop("error", format!("the lease on provider {} is no longer held by this sync: it settled nothing more", run.rec.name)).into())
            }
            // Its principal was disabled while a long list was being settled.
            Err(e) if error::code_of(&e) == ErrorCode::Forbidden => Err(Stop("disabled", format!("{e:#}: it settled nothing more")).into()),
            Err(e) => Err(e.context(format!("settling the commitments of {} {}", o.object, o.id))),
        }
    }

    /// A fact whose object belongs to another owner than when it was written (a ticket given
    /// to another contact): it has to leave the subject it is in, whether its text changed or
    /// not. Erasing the new owner must take it, and erasing the old one must not. A revision
    /// would stay in its predecessor's subject, so the fact is written anew in the new
    /// subject and then forgotten in the old one, as the provider's own deletion.
    ///
    /// The move is kept in the map while it lasts, in a row of the object beside the fact's
    /// own: facet `<facet>~moving`, the new subject, the record of the copy there and the
    /// fact's hash, `pending` while the gate has not committed the copy and `active` once it
    /// has. The fact's own row keeps pointing at the old record until the move is done.
    ///
    /// 1. The fact is written into the new subject, and the copy's row is saved.
    /// 2. While the copy is **not committed** (quarantined, or waiting for a reviewer) the
    ///    old record stays the current fact: there is never no committed copy. The copy is
    ///    not written again, and when the object is deleted outside the copy is deleted
    ///    with it, because its row is a row of the object.
    /// 3. Once the copy is **committed**, its row is saved as `active`, and only then is the
    ///    old record forgotten; last, the fact's row takes the new subject and record and
    ///    the copy's row becomes a tombstone. If that last write is lost, the next sync
    ///    finds the old record gone and an `active` copy: the move is finished from there,
    ///    not taken for a fact that was deleted here.
    ///
    /// A fact stays deleted when its old record was deleted here by someone else: before
    /// any copy existed, or while the copy was still `pending` (this engine forgets the old
    /// record only after the copy's row says `active`). The copy, if there is one, is then
    /// deleted too, and the fact's row becomes `erased`. A copy that was itself deleted or
    /// rejected here is not made again for the same state of the fact.
    ///
    /// The answer is the rows to save at the end; none when the map stays as it is.
    async fn move_fact(
        &self,
        run: &mut Run<'_>,
        item: &ExternalItem,
        f: &ExternalFact,
        (from, copy): (&ExternalId, Option<&ExternalId>),
        subject: &str,
        hash: &str,
    ) -> anyhow::Result<Vec<ExternalId>> {
        let (tenant, provider) = (run.rec.tenant.clone(), run.rec.name.clone());
        let (o, at) = (&item.object, item.updated_at);
        let facet = moving(&f.facet);
        let erased = |run: &Run<'_>| Self::row(run, o, &f.facet, subject, (None, None, ExternalStatus::Erased), at);
        let closed = |run: &Run<'_>| Self::row(run, o, &facet, subject, (None, None, ExternalStatus::Deleted), at);
        // A copy begun for another owner, or for another state of the fact, is not this one's.
        //
        // Known limits of a move that was interrupted and meets a second event before it is
        // recovered (stated in the providers guide):
        // - The last map write failed after the old record was forgotten, and the fact reads
        //   differently when the object comes by again: the committed copy is given up here
        //   as one for another state, the old record is found gone, and the fact becomes
        //   `erased`, in no subject, although nobody deleted it here.
        // - The copy was held back by the gate and the write of its row failed, and the
        //   object is deleted outside before it comes by again: the deletion forgets the
        //   records the map names, and the copy that waits stays in the new subject.
        let mut copy = copy;
        if let Some(c) = copy.filter(|c| c.subject != subject || c.content_hash.as_deref() != Some(hash)) {
            if !c.status.is_tombstone() && !self.abandon_copy(run, o, c).await? {
                return Ok(vec![]);
            }
            copy = None;
        }
        let source_gone = match from.record_id {
            Some(id) => self.engine.get_record(&tenant, id).await?.is_none(),
            None => false,
        };
        match copy.map(|c| (c, c.status)) {
            // The copy for this state of the fact was deleted or rejected here: not again.
            Some((_, ExternalStatus::Erased)) => {
                run.counts.suppressed += 1;
                return Ok(if source_gone { vec![erased(run)] } else { vec![] });
            }
            Some((c, status @ (ExternalStatus::Pending | ExternalStatus::Active))) => {
                let there = match c.record_id {
                    Some(id) => match self.engine.get_record(&tenant, id).await? {
                        // Corrected here since (the console's edit, a reviewer's wording): the
                        // copy is the current version of that chain, as for any fact.
                        Some(m) if m.status == MemoryStatus::Superseded => self.head_of(&tenant, &m.subject, id).await?,
                        other => other,
                    },
                    None => None,
                };
                let waits = there.as_ref().is_some_and(|m| matches!(m.status, MemoryStatus::Candidate | MemoryStatus::Quarantined));
                let committed = there.as_ref().filter(|m| m.status == MemoryStatus::Committed).map(|m| m.id);
                // The old record went while the copy's row still said `pending`: that was not
                // this engine (it waits for `active`), so the fact was deleted here, and the
                // copy is not what is left of it.
                if source_gone && status == ExternalStatus::Pending {
                    run.counts.suppressed += 1;
                    if let Some(m) = &there {
                        if self.forget_record(run, m.id, c).await?.is_none() {
                            return Ok(vec![]);
                        }
                    }
                    return Ok(vec![erased(run), closed(run)]);
                }
                let Some(id) = committed else {
                    if waits {
                        run.counts.not_committed += 1;
                        return Ok(vec![]);
                    }
                    // Deleted or rejected here: the old record stays where it is, and this
                    // state of the fact is not offered again.
                    run.counts.suppressed += 1;
                    return Ok(vec![Self::row(run, o, &facet, subject, (None, Some(hash.to_string()), ExternalStatus::Erased), at)]);
                };
                // Saved before the old record is forgotten, also when the row is `active` already
                // but names a version that was corrected since: should the last map write be
                // lost, the row must name the record that is the copy now, or a later deletion
                // of the object would forget the superseded version and leave this one.
                if status == ExternalStatus::Pending || c.record_id != Some(id) {
                    self.map_put(run, &[Self::row(run, o, &facet, subject, (Some(id), Some(hash.to_string()), ExternalStatus::Active), at)]).await?;
                }
                return self.finish_move(run, item, f, from, (Some(id), source_gone), subject, hash).await;
            }
            _ => {}
        }
        // No copy yet. An old record that is gone was deleted here: the fact stays deleted.
        if source_gone {
            run.counts.suppressed += 1;
            return Ok(vec![erased(run)]);
        }
        // This state of the fact, written into the new subject by a try whose row was lost.
        let there = self.engine.list(Some(tenant.clone()), Some(subject.to_string()), None, 1000, 0, true).await?;
        let found = |status: fn(&MemoryStatus) -> bool| {
            there.iter().find(|m| status(&m.status) && written_for(m, &provider, o, &f.facet) && m.metadata["provider"]["hash"] == json!(hash)).map(|m| m.id)
        };
        let (id, committed) = if let Some(id) = found(|s| *s == MemoryStatus::Committed) {
            (Some(id), true)
        } else if let Some(id) = found(|s| matches!(s, MemoryStatus::Candidate | MemoryStatus::Quarantined)) {
            (Some(id), false)
        } else {
            self.guard(run).await?;
            let r = match run.caller.remember(Self::write_of(run, item, f, subject, hash)).await {
                Ok(r) => r,
                Err(e) if forbidden(&e) => {
                    run.counts.denied += 1;
                    return Ok(vec![]);
                }
                Err(e) => return Err(e.context(format!("writing {} {} ({}) in its new subject", o.object, o.id, f.facet))),
            };
            let committed = r.status == MemoryStatus::Committed;
            if committed {
                run.counts.created += 1;
            }
            // A record that was there already is this fact's only when this provider wrote
            // it for this fact (see `upsert`).
            let ours = !r.deduplicated || self.engine.get_record(&tenant, r.id).await?.is_some_and(|m| written_for(&m, &provider, o, &f.facet));
            (ours.then_some(r.id), committed)
        };
        if !committed {
            run.counts.not_committed += 1;
            return Ok(id.map(|id| Self::row(run, o, &facet, subject, (Some(id), Some(hash.to_string()), ExternalStatus::Pending), at)).into_iter().collect());
        }
        // Saved before the old record is forgotten: from here on a sync that finds the old
        // record gone knows why.
        if let Some(id) = id {
            self.map_put(run, &[Self::row(run, o, &facet, subject, (Some(id), Some(hash.to_string()), ExternalStatus::Active), at)]).await?;
        }
        self.finish_move(run, item, f, from, (id, false), subject, hash).await
    }

    /// The end of a move whose copy is committed (and its row saved as such): the old
    /// record is forgotten, the fact's row takes the new subject and record, the copy's row
    /// is closed.
    #[allow(clippy::too_many_arguments)]
    async fn finish_move(
        &self,
        run: &mut Run<'_>,
        item: &ExternalItem,
        f: &ExternalFact,
        from: &ExternalId,
        (copy, source_gone): (Option<Uuid>, bool),
        subject: &str,
        hash: &str,
    ) -> anyhow::Result<Vec<ExternalId>> {
        if let Some(id) = from.record_id.filter(|id| !source_gone && Some(*id) != copy) {
            // Refused by the authorizer: the rows stay, and the move is finished the next
            // time the object comes by.
            if self.forget_record(run, id, from).await?.is_none() {
                return Ok(vec![]);
            }
        }
        let (o, at) = (&item.object, item.updated_at);
        let mut rows = vec![Self::row(run, o, &f.facet, subject, (copy, Some(hash.to_string()), ExternalStatus::Active), at)];
        if copy.is_some() {
            rows.push(Self::row(run, o, &moving(&f.facet), subject, (None, None, ExternalStatus::Deleted), at));
        }
        Ok(rows)
    }

    /// Give up the copy of a move that is not going on (the object has another owner again,
    /// or the fact reads differently): its record is forgotten and its row closed. False
    /// when the authorizer refused; the row then stays for the next try.
    ///
    /// Known limit: a copy that a legal hold keeps is closed as `deleted` like any other. Its
    /// record stays until the hold is released (the deletion request made here is carried
    /// out then), and the map does not count it as held in the meantime.
    async fn abandon_copy(&self, run: &mut Run<'_>, o: &ObjectRef, copy: &ExternalId) -> anyhow::Result<bool> {
        if let Some(id) = copy.record_id {
            if self.forget_record(run, id, copy).await?.is_none() {
                return Ok(false);
            }
        }
        self.map_put(run, &[Self::row(run, o, &copy.facet, &copy.subject, (None, None, ExternalStatus::Deleted), copy.external_updated_at)]).await?;
        Ok(true)
    }

    /// Forget a fact's record as the provider, with every other version of it. `None` when
    /// the authorizer refused.
    ///
    /// The id map names one version of a fact. The versions it superseded are still stored (a
    /// recall of the past returns them) and hold what the fact said before; and a version that
    /// was corrected here since the last sync (in the console) has a newer one the map does not
    /// name yet. A fact that is deleted in the outside system goes in all its versions (GOV-09):
    /// everything linked to the record through `supersedes`, in either direction.
    ///
    /// `row` is the map's row for the fact: where the record is, and which fact of which
    /// object it holds. The versions are looked for in that subject also when the record itself
    /// is gone (forgotten by its id, by an administrator), and by what every record of a sync
    /// says of itself (`metadata.provider`: the object and the facet) as well as by the links:
    /// when the record that held a link is the one that is gone, the versions on the other
    /// side of it are still known for what they are.
    async fn forget_record(&self, run: &mut Run<'_>, id: Uuid, row: &ExternalId) -> anyhow::Result<Option<ExternalStatus>> {
        let tenant = run.rec.tenant.clone();
        let mut versions = vec![id];
        {
            let subject = self.engine.get_record(&tenant, id).await?.map_or_else(|| row.subject.clone(), |m| m.subject);
            // The subject's records, every status, straight from the store: the links run
            // between them. Not the list a reader gets, which leaves out records with a
            // label the policy denies; a version is deleted whatever its labels.
            let mut all: Vec<Memory> = vec![];
            loop {
                let page = self
                    .engine
                    .store
                    .list(&ListQuery {
                        tenant: tenant.clone(),
                        subject: Some(subject.clone()),
                        kinds: None,
                        include_inactive: true,
                        limit: 1000,
                        offset: all.len(),
                        before: None,
                        denied_labels: vec![],
                        scope: Scope::default(),
                        shared_agents: vec![],
                        session: None,
                        tags: None,
                        live_at: None,
                        fresh_only: false,
                        occurred: None,
                    })
                    .await?;
                let n = page.len();
                all.extend(page);
                if n < 1000 {
                    break;
                }
            }
            // What this provider wrote for the fact, in any version. (The copy of a fact that
            // is moving has the fact's own facet in its records.)
            let object = ObjectRef::new(&row.object, row.external_id.clone());
            let facet = row.facet.strip_suffix(MOVING).unwrap_or(&row.facet);
            for r in &all {
                if holds_fact(r, &run.rec.name, &object, facet) && !versions.contains(&r.id) {
                    versions.push(r.id);
                }
            }
            // The chain the record is in. Each pass adds what is linked to a version found so
            // far, earlier or later; it ends when a pass adds nothing.
            loop {
                let before = versions.len();
                for r in &all {
                    let Some(earlier) = r.supersedes else { continue };
                    match (versions.contains(&r.id), versions.contains(&earlier)) {
                        (true, false) => versions.push(earlier),
                        (false, true) => versions.push(r.id),
                        _ => {}
                    }
                }
                if versions.len() == before {
                    break;
                }
            }
        }
        // The record the map names goes last, and each other one before those it was found
        // through: should the run stop in between, what is left is still linked to the record
        // the map names, and the next run finds it again.
        let mut status = ExternalStatus::Deleted;
        for version in versions.into_iter().rev() {
            match self.forget_one(run, version).await? {
                None => return Ok(None),
                Some(ExternalStatus::Held) => status = ExternalStatus::Held,
                Some(_) => {}
            }
        }
        Ok(Some(status))
    }

    /// Forget one record as the provider. `None` when the authorizer refused.
    async fn forget_one(&self, run: &mut Run<'_>, id: Uuid) -> anyhow::Result<Option<ExternalStatus>> {
        self.guard(run).await?;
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

    /// The rows of an object whose subject a legal hold kept back from its deletion: once
    /// nothing of the subject is left (the hold was released and the deletion request carried
    /// out, GOV-09), the object's row and the rows of its facts, kept back together, are
    /// `deleted`. While records remain they stay `held`.
    async fn release_held(&self, run: &Run<'_>, rows: &[ExternalId], subject: &str) -> anyhow::Result<()> {
        if self.engine.store.forget_count(&run.rec.tenant, ForgetScope::Subject, subject).await? != 0 {
            return Ok(());
        }
        let done: Vec<ExternalId> =
            rows.iter().filter(|r| r.status == ExternalStatus::Held).map(|r| ExternalId { status: ExternalStatus::Deleted, synced_at: Utc::now(), ..r.clone() }).collect();
        self.map_put(run, &done).await
    }

    /// Bring the held rows of the map up to date at the end of a sync. The outside system
    /// reports a deletion once (or for as long as it is the newest), so a held object is not
    /// handed over again when its hold is released: the map is looked through instead,
    /// whenever it has a held row at all.
    ///
    /// Only objects with a subject of their own are settled here: for them "nothing of the
    /// subject is left" says the deletion was carried out. Known limits, stated in the
    /// providers guide:
    /// - A held row of an object that lives in another's subject (a ticket) keeps no record
    ///   id and no reference to its deletion request, so it stays `held` after the release.
    /// - A subject that holds any record again (one written there after the deletion, by
    ///   anyone) keeps its object's rows `held`: what is counted is the subject as it is,
    ///   not the records the deletion covered. The counts can overstate holds in both cases.
    /// - The whole map of the provider is read, page by page, at the end of every finished
    ///   sync for as long as it has any `held` row: the stores page the map by key, not by
    ///   status. That is not only while a hold lasts. The rows of the first two limits stay
    ///   `held` after the release, and with them the pass goes on. Without a held row it is
    ///   skipped. The one way to be rid of such rows is to remove the provider and add it
    ///   again, which starts a new map (and forgets its tombstones).
    async fn settle_held(&self, run: &Run<'_>) -> anyhow::Result<()> {
        let (tenant, name) = (run.rec.tenant.as_str(), run.rec.name.as_str());
        if !self.engine.store.external_id_counts(tenant, name).await?.iter().any(|(s, n)| *s == ExternalStatus::Held && *n > 0) {
            return Ok(());
        }
        const PAGE: usize = 1000;
        let mut after: Option<(String, String, String)> = None;
        loop {
            let page = self.engine.store.external_ids_page(tenant, name, after.as_ref().map(|(o, e, f)| (o.as_str(), e.as_str(), f.as_str())), PAGE).await?;
            for t in page.iter().filter(|r| r.facet.is_empty() && r.status == ExternalStatus::Held) {
                if run.objects.get(t.object.as_str()).is_some_and(|k| k.owns_subject) {
                    let rows = self.engine.store.external_ids_of(tenant, name, &t.object, &t.external_id).await?;
                    self.release_held(run, &rows, &t.subject).await?;
                }
            }
            match page.last() {
                Some(l) if page.len() == PAGE => after = Some((l.object.clone(), l.external_id.clone(), l.facet.clone())),
                _ => return Ok(()),
            }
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
        // TR-TPL-05: what was promised about an object that is gone will not be done through
        // it. The open commitments that name it are cancelled, whether or not the object's
        // records are deleted here; one never synced can still have been named.
        if kind.settles {
            let gone = Settlement { outcome: Outcome::Cancelled, at: None };
            self.settle(run, o, "", Some(gone), Some("object_deleted")).await?;
        }
        if !run.rec.config.propagate_deletions && !kind.public_only {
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
            if t.status == ExternalStatus::Held && kind.owns_subject {
                self.release_held(run, &rows, &subject).await?;
            }
            return Ok(());
        }
        let status = if kind.owns_subject {
            self.guard(run).await?;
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
            for (id, of) in rows.iter().filter(|r| !r.status.is_tombstone()).filter_map(|r| r.record_id.map(|id| (id, r))) {
                match self.forget_record(run, id, of).await? {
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
            // A long listing outlasts a lease as a long pull does: the lease is checked and
            // renewed between its pages, so the listing is not lost to another sync that
            // found the lease run out.
            let mut tries = 0;
            let page = loop {
                self.guard(run).await?;
                match provider.snapshot(o.name, cursor.as_deref()).await {
                    Ok(page) => break page,
                    // A rate limit in the middle of the listing: the page is asked for again
                    // after the wait the API named, a few times, with what was listed so far
                    // kept. Giving up at once would start the listing over at the next sync,
                    // and a large account that is limited often would never get through it.
                    // The lease is checked and renewed after each wait (the guard above).
                    //
                    // Only when the wait is short. The API's wait is kept in full, never cut:
                    // a longer one ends the sync `rate_limited` with that wait, as for a pull.
                    Err(ProviderError::RateLimited { retry_after_secs })
                        if tries < SNAPSHOT_RETRIES && retry_after_secs.unwrap_or(SNAPSHOT_DEFAULT_WAIT_SECS) <= SNAPSHOT_WAIT_SECS =>
                    {
                        tries += 1;
                        tokio::time::sleep(std::time::Duration::from_secs(retry_after_secs.unwrap_or(SNAPSHOT_DEFAULT_WAIT_SECS).max(1))).await;
                    }
                    // The error as the provider gave it: the caller schedules the next try by its kind.
                    Err(e) => return Err(anyhow::Error::new(e)),
                }
            };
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
        let allowed = allowed_deletions(mapped.len(), self.engine.cfg.providers.max_delete_fraction);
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
            // With its status: a disabled principal ends the sync `disabled`, not as an error.
            self.may_write(run).await.map_err(|(status, why)| Stop(status, why))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use memhouse_conformance::fakes::HashEmbedder;
    use memhouse_core::{Config, Store};
    use memhouse_store_sqlite::SqliteStore;

    #[test]
    fn the_share_a_comparison_may_delete_is_rounded_down_and_never_under_one() {
        for (mapped, fraction, allowed) in [
            (6, 0.2, 1),
            (10, 0.2, 2),
            (9, 0.2, 1),
            (5, 0.2, 1),
            (3, 0.2, 1),
            (0, 0.2, 1),
            (100, 0.2, 20),
            (7, 1.0, 7),
            (7, 0.0, 1),
            (100, 0.29, 29),
            (1000, 0.007, 7),
            (10, 0.25, 2),
        ] {
            assert_eq!(allowed_deletions(mapped, fraction), allowed, "{mapped} mapped at {fraction}");
        }
    }

    const T: &str = "acme";

    async fn syncer() -> (Syncer, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&dir.path().join("db").join("memhouse.db"), "").unwrap());
        let embedder = Arc::new(HashEmbedder::new(64));
        store.migrate(64, &embedder.id).await.unwrap();
        let mut cfg = Config::default();
        cfg.memory.tenant = T.into();
        cfg.enrich.enabled = false;
        let syncer = Syncer::new(Engine::new(store, embedder, None, cfg)).unwrap();
        let config = ProviderConfig { secret_env: "CRM_TOKEN".into(), subject_prefix: "hubspot:".into(), ..Default::default() };
        syncer.add(AddProvider { tenant: None, name: "hubspot".into(), kind: "hubspot".into(), config }, "admin:test").await.unwrap();
        (syncer, dir)
    }

    #[tokio::test]
    async fn a_removal_that_waits_for_syncs_is_refused_while_one_holds_the_lease() {
        let (syncer, _dir) = syncer().await;
        let store = syncer.engine.store.clone();
        // A sync is under way: it holds the lease.
        let taken = store.provider_lease(T, "hubspot", Utc::now(), LEASE_SECS).await.unwrap().unwrap();
        let e = syncer.remove_idle(None, "hubspot", "admin:test").await.unwrap_err();
        assert_eq!(error::code_of(&e), ErrorCode::Conflict, "{e:#}");
        let rec = store.provider_get(T, "hubspot").await.unwrap().expect("the provider is still there");
        assert_eq!(rec.lease_until, Some(taken), "and the sync's lease is as it was");
        assert!(store.principal_get(&rec.principal_id).await.unwrap().unwrap().disabled_at.is_none());
        // The sync ends and releases it: the removal goes through, and no sync starts after.
        store.provider_progress(T, "hubspot", &rec.state, rec.next_due_at, taken, true, LEASE_SECS).await.unwrap();
        assert!(syncer.remove_idle(None, "hubspot", "admin:test").await.unwrap());
        assert!(store.provider_get(T, "hubspot").await.unwrap().is_none());
        assert!(store.principal_get(&rec.principal_id).await.unwrap().unwrap().disabled_at.is_some());
        assert!(syncer.sync(None, "hubspot", RunOptions::of(&syncer.engine.cfg.providers)).await.is_err());
        // Gone: not an error, the caller decides what that means.
        assert!(!syncer.remove_idle(None, "hubspot", "admin:test").await.unwrap());
    }

    #[tokio::test]
    async fn a_write_begins_with_at_least_half_a_lease_and_not_at_all_once_the_lease_is_lost() {
        let (syncer, _dir) = syncer().await;
        let store = syncer.engine.store.clone();
        let taken = store.provider_lease(T, "hubspot", Utc::now(), LEASE_SECS).await.unwrap().unwrap();
        let rec = store.provider_get(T, "hubspot").await.unwrap().unwrap();
        let who = syncer.identity(&rec).await.unwrap();
        let mut run =
            Run { rec: &rec, lease: taken, saved: (rec.state.clone(), rec.next_due_at), caller: syncer.engine.caller(who), objects: HashMap::new(), counts: SyncCounts::default() };
        // With time enough left the lease is left alone.
        syncer.guard(&mut run).await.unwrap();
        assert_eq!(run.lease, taken);
        // A run for which the lease it holds is too short (here: one that wants an hour
        // ahead of every write) renews it before the write, in the store, and nothing but
        // the lease moves.
        let wary = syncer.clone().with_renewal_below(3600);
        wary.guard(&mut run).await.unwrap();
        assert!(run.lease > taken, "{:?} then {:?}", taken, run.lease);
        let stored = store.provider_get(T, "hubspot").await.unwrap().unwrap();
        assert_eq!((stored.lease_until, &stored.state, stored.next_due_at), (Some(run.lease), &rec.state, rec.next_due_at));
        // Another sync holds the provider (this run's lease ran out and was taken): the run
        // stops before the write, and the holder's lease is untouched.
        let theirs = store.provider_progress(T, "hubspot", &rec.state, rec.next_due_at, run.lease, false, LEASE_SECS).await.unwrap().unwrap();
        let e = wary.guard(&mut run).await.unwrap_err();
        assert!(e.downcast_ref::<Stop>().is_some_and(|s| s.0 == "error" && s.1.contains("no longer held")), "{e:#}");
        assert_eq!(store.provider_get(T, "hubspot").await.unwrap().unwrap().lease_until, Some(theirs));
    }

    #[tokio::test]
    async fn an_add_that_is_refused_or_changes_an_existing_provider_leaves_a_disabled_principal_disabled() {
        let (syncer, _dir) = syncer().await;
        let (engine, id) = (syncer.engine.clone(), principal_id("hubspot"));
        // An administrator disabled the provider's principal.
        engine.principal_set_disabled(T, &id, true, "admin:test").await.unwrap();
        let config = |prefix: &str| ProviderConfig { secret_env: "CRM_TOKEN".into(), subject_prefix: prefix.into(), ..Default::default() };
        // An `add` that looked before the provider was there (another add was faster) and
        // asks for another prefix: refused by the store, and nothing of the principal changed.
        let refused = syncer.add_as_seen(T, "hubspot", "hubspot", config("elsewhere:"), None, "admin:late").await.unwrap_err();
        assert_eq!(error::code_of(&refused), ErrorCode::Conflict);
        let p = engine.store.principal_get(&id).await.unwrap().unwrap();
        assert!(p.disabled_at.is_some(), "a refused add does not enable a principal");
        assert_eq!(p.subjects, ["hubspot:*"], "nor move its subjects");
        // One that settles commitments is held to the account that was stored first as well.
        let desk = |url: &str| ProviderConfig { base_url: Some(url.into()), ..config("desk:") };
        syncer.add(AddProvider { tenant: None, name: "desk".into(), kind: "zendesk".into(), config: desk("https://a.example.test") }, "admin:test").await.unwrap();
        let refused = syncer.add_as_seen(T, "desk", "zendesk", desk("https://b.example.test"), None, "admin:late").await.unwrap_err();
        assert_eq!(error::code_of(&refused), ErrorCode::Conflict);
        assert_eq!(engine.store.provider_get(T, "desk").await.unwrap().unwrap().config.base_url.as_deref(), Some("https://a.example.test"));
        // The same add with the stored prefix is a change of the provider's settings: it is
        // made, and the principal is still not enabled by it.
        let changed = syncer.add_as_seen(T, "hubspot", "hubspot", ProviderConfig { interval_secs: Some(60), ..config("hubspot:") }, None, "admin:late").await.unwrap();
        assert_eq!(changed.config.interval_secs, Some(60));
        assert!(engine.store.principal_get(&id).await.unwrap().unwrap().disabled_at.is_some());
        // Removed and added anew, the provider's principal is enabled again, and the new
        // provider is due at once and holds no lease.
        assert!(syncer.remove(None, "hubspot", "admin:test").await.unwrap());
        let anew = syncer.add(AddProvider { tenant: None, name: "hubspot".into(), kind: "hubspot".into(), config: config("hubspot:") }, "admin:test").await.unwrap();
        assert!(engine.store.principal_get(&id).await.unwrap().unwrap().disabled_at.is_none());
        assert!(anew.next_due_at.is_some_and(|t| t <= Utc::now()) && anew.lease_until.is_none() && anew.enabled);
    }

    #[tokio::test]
    async fn an_add_whose_principal_id_another_tenant_has_leaves_no_row_and_no_audit_event() {
        let (syncer, _dir) = syncer().await;
        let engine = syncer.engine.clone();
        // Another tenant has a provider, and so a principal, of the name this one asks for.
        let theirs = memhouse_core::admin::PrincipalRequest { subjects: vec!["zendesk:*".into()], can_commit: true, ..Default::default() };
        engine.principal_put("globex", &principal_id("zendesk"), &theirs, "admin:globex").await.unwrap();
        let config = ProviderConfig { secret_env: "CRM_TOKEN".into(), subject_prefix: "zendesk:".into(), ..Default::default() };
        for _ in 0..2 {
            let e = syncer.add(AddProvider { tenant: None, name: "zendesk".into(), kind: "hubspot".into(), config: config.clone() }, "admin:test").await.unwrap_err();
            assert_eq!(error::code_of(&e), ErrorCode::Conflict, "{e:#}");
        }
        assert!(engine.store.provider_get(T, "zendesk").await.unwrap().is_none(), "a refused add stores no provider");
        let log = engine.store.audit_log(T, 100).await.unwrap();
        assert_eq!(log.iter().filter(|a| a.action == "provider.add").count(), 1, "only the add of the first provider is in the log");
    }

    #[tokio::test]
    async fn an_add_does_not_answer_success_for_a_provider_without_a_due_time() {
        let (syncer, _dir) = syncer().await;
        let store = syncer.engine.store.clone();
        let config = || ProviderConfig { secret_env: "CRM_TOKEN".into(), subject_prefix: "second:".into(), ..Default::default() };
        // A provider whose row was stored and whose due time was not (an add that stopped
        // there), and whose lease is not free.
        let now = Utc::now();
        let row = ProviderRecord {
            tenant: T.into(),
            name: "second".into(),
            kind: "hubspot".into(),
            principal_id: principal_id("second"),
            config: config(),
            enabled: true,
            state: SyncState { status: "never".into(), ..Default::default() },
            next_due_at: None,
            lease_until: None,
            created_at: now,
            created_by: "admin:test".into(),
            updated_at: now,
        };
        let audit = AuditEntry { actor: "admin:test".into(), action: "provider.add".into(), subject: None, memory_id: None, detail: json!({ "provider": "second" }) };
        store.provider_configure(&row, false, &audit).await.unwrap();
        let lease = store.provider_lease(T, "second", Utc::now(), LEASE_SECS).await.unwrap().unwrap();
        let again = AddProvider { tenant: None, name: "second".into(), kind: "hubspot".into(), config: config() };
        let e = syncer.add(again.clone(), "admin:test").await.unwrap_err();
        assert_eq!(error::code_of(&e), ErrorCode::Conflict, "not scheduled is not success: {e:#}");
        assert!(format!("{e:#}").contains("again"));
        // The lease is free again: the same add makes the provider due.
        store.provider_progress(T, "second", &row.state, None, lease, true, LEASE_SECS).await.unwrap();
        let rec = syncer.add(again.clone(), "admin:test").await.unwrap();
        let due = rec.next_due_at.expect("due");
        assert!(due <= Utc::now() && rec.lease_until.is_none());
        // And one more add leaves the due time where it is.
        let later = store.provider_get(T, "second").await.unwrap().unwrap();
        assert_eq!(syncer.add(again, "admin:test").await.unwrap().next_due_at, later.next_due_at);
        assert_eq!(later.next_due_at, Some(due));
    }
}

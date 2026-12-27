// SPDX-License-Identifier: Apache-2.0
//! Economics (G25): the cost and value meter of a tenant and its agents (ECON-01), and the
//! tenant's budget and quotas (ECON-06). `docs/economics.md` is the reader's account.
//!
//! **The meter** counts, per tenant, principal and hour: memory operations by kind and
//! outcome, model calls with their tokens and cost by purpose and tier, the tokens recall
//! injected, and two estimates (tokens and turns avoided). It holds numbers only: no content
//! and no query text. Operations add to a map in memory ([`Meter`]); the map is written to the
//! store by additive upserts on a short interval and at shutdown, so the request path never
//! waits for it and several processes of one deployment add up. What is lost when a process
//! dies is at most what it counted since its last flush.
//!
//! **The budget** does not rely on that lossy path. Every model call goes through
//! [`ModelGate::call`]: the largest cost the call can have is reserved against the tenant's
//! period row in one store transaction before the model is asked, and settled to the actual
//! cost after it. A reservation that is refused means no call. A store error on the way means
//! no call either (ECON-06: the cap fails closed), and never stops a write or a governance
//! step, which do not pass through here.

use crate::config::{BudgetsConfig, Config};
use crate::intake::AuditEntry;
use crate::traits::{ChatModel, Store};
use crate::types::LlmUsage;
use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// The metrics of a meter row (`mh_usage.metric`). `name` and `detail` say what is counted:
/// the operation and its outcome, or the purpose and tier of a model call; both are empty for
/// the recall counters, which have no further dimension.
pub mod metric {
    pub const OP: &str = "op";
    pub const MODEL_CALLS: &str = "model.calls";
    pub const MODEL_INPUT_TOKENS: &str = "model.input_tokens";
    pub const MODEL_OUTPUT_TOKENS: &str = "model.output_tokens";
    pub const MODEL_COST: &str = "model.cost_micro_usd";
    /// Calls that came back with no cost, or with neither a cost nor a token count: counted,
    /// never added to the cost as zero.
    pub const MODEL_UNPRICED: &str = "model.unpriced_calls";
    pub const MODEL_FAILED: &str = "model.failed_calls";
    /// Calls not made because the budget refused them (`detail` is the tier asked for).
    pub const MODEL_REFUSED: &str = "model.refused_calls";
    pub const RECALLS: &str = "recall.count";
    pub const TOKENS_INJECTED: &str = "recall.tokens_injected";
    pub const SOURCE_TOKENS: &str = "recall.source_tokens";
    pub const TOKENS_AVOIDED: &str = "recall.tokens_avoided_est";
    /// Recalls whose estimate was cut at `usage.avoided_tokens_cap`.
    pub const AVOIDED_CAPPED: &str = "recall.avoided_capped";
    pub const TURNS_AVOIDED: &str = "recall.turns_avoided_est";
}

/// One counter of the meter for one hour: what a flush adds to the store, and what a read
/// returns. `value` is added to the stored value, never written over it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageDelta {
    pub tenant: String,
    /// Who asked: the principal of an operation, or the name of the background work
    /// (`enrich`) for a model call no principal asked for.
    pub principal: String,
    /// The start of the hour (UTC) the counts fall in.
    pub bucket: DateTime<Utc>,
    pub metric: String,
    pub name: String,
    pub detail: String,
    pub value: i64,
}

/// What a tenant stores, sampled when the meter is flushed: one row per tenant and hour, the
/// latest sample of the hour.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StorageSample {
    pub tenant: String,
    pub bucket: DateTime<Utc>,
    /// Records of every state (a superseded version takes room like a current one).
    pub records: i64,
    /// Bytes of the records' content (UTF-8), not the size of the database on disk.
    pub bytes: i64,
    pub sampled_at: DateTime<Utc>,
}

/// One limit of a tenant's budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(tag = "mode", content = "cap", rename_all = "snake_case")]
pub enum Limit {
    /// The deployment's default (`[budgets]`).
    #[default]
    Default,
    /// No limit for this tenant, whatever the default is.
    Unlimited,
    /// This much: micro-USD for spend, records or bytes for the quotas.
    Capped(u64),
}

impl Limit {
    pub fn mode(&self) -> &'static str {
        match self {
            Limit::Default => "default",
            Limit::Unlimited => "unlimited",
            Limit::Capped(_) => "capped",
        }
    }

    pub fn cap(&self) -> Option<u64> {
        match self {
            Limit::Capped(n) => Some(*n),
            _ => None,
        }
    }

    /// A stored limit. An unknown mode, or `capped` without a cap, is an error: it must not
    /// read as "no limit".
    pub fn stored(mode: &str, cap: Option<i64>) -> anyhow::Result<Limit> {
        match (mode, cap) {
            ("default", _) => Ok(Limit::Default),
            ("unlimited", _) => Ok(Limit::Unlimited),
            ("capped", Some(n)) if n >= 0 => Ok(Limit::Capped(n as u64)),
            (m, c) => anyhow::bail!("a stored budget limit is unreadable (mode {m:?}, cap {c:?})"),
        }
    }

    /// The limit in force, given the deployment's default (`0` there means none).
    pub fn effective(&self, default: u64) -> Option<u64> {
        match self {
            Limit::Default => (default > 0).then_some(default),
            Limit::Unlimited => None,
            Limit::Capped(n) => Some(*n),
        }
    }
}

/// A tenant's budget and quotas (`mh_tenant_budget`). They are an operator's limits on a
/// tenant, not part of the tenant's policy: nothing a policy version sets can loosen them,
/// and a change needs no policy approval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TenantBudget {
    pub tenant: String,
    /// Model spend per period, in micro-USD.
    pub spend: Limit,
    pub records: Limit,
    pub bytes: Limit,
    pub updated_at: DateTime<Utc>,
    pub updated_by: String,
    pub reason: String,
}

/// A change to a tenant's budget: the limits it names; the others stay.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BudgetChange {
    pub tenant: String,
    pub spend: Option<Limit>,
    pub records: Option<Limit>,
    pub bytes: Option<Limit>,
    pub by: String,
    pub reason: String,
    pub at: DateTime<Utc>,
    /// The period the change is made in: its marks are cleared, so that a threshold crossed
    /// again under the new budget is audited again.
    pub period_start: DateTime<Utc>,
}

impl BudgetChange {
    /// The budget after the change, and the audit event of the change (`budget.set`): who,
    /// why, the limits before and after. Called by the store inside the transaction that
    /// read `old`.
    pub fn apply(&self, old: Option<&TenantBudget>) -> (TenantBudget, AuditEntry) {
        let new = TenantBudget {
            tenant: self.tenant.clone(),
            spend: self.spend.or(old.map(|o| o.spend)).unwrap_or_default(),
            records: self.records.or(old.map(|o| o.records)).unwrap_or_default(),
            bytes: self.bytes.or(old.map(|o| o.bytes)).unwrap_or_default(),
            updated_at: self.at,
            updated_by: self.by.clone(),
            reason: self.reason.clone(),
        };
        let limits = |b: &TenantBudget| json!({ "spend_micro_usd": b.spend, "records": b.records, "bytes": b.bytes });
        let audit = AuditEntry {
            actor: self.by.clone(),
            action: "budget.set".into(),
            subject: None,
            memory_id: None,
            detail: json!({ "reason": self.reason, "before": old.map(limits), "after": limits(&new) }),
        };
        (new, audit)
    }
}

/// What is marked once per period on a tenant's period row, each with an audit event written
/// in the same transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mark {
    /// Spend reached the soft threshold.
    Soft,
    /// Deferrable work (consolidation) was refused.
    Deferred,
    /// The large model was refused: the tier is lowered.
    Lowered,
    /// A call was refused at the hard cap.
    Capped,
    /// A write was refused at the storage quota.
    Quota,
}

impl Mark {
    pub const ALL: [Mark; 5] = [Mark::Soft, Mark::Deferred, Mark::Lowered, Mark::Capped, Mark::Quota];

    /// The column of `mh_budget_period` that holds when it was first marked.
    pub fn column(&self) -> &'static str {
        match self {
            Mark::Soft => "soft_at",
            Mark::Deferred => "deferred_at",
            Mark::Lowered => "lowered_at",
            Mark::Capped => "capped_at",
            Mark::Quota => "quota_at",
        }
    }

    pub fn action(&self) -> &'static str {
        match self {
            Mark::Soft => "budget.soft_threshold",
            Mark::Deferred => "budget.work_deferred",
            Mark::Lowered => "budget.tier_lowered",
            Mark::Capped => "budget.cap_reached",
            Mark::Quota => "budget.quota_reached",
        }
    }
}

/// A tenant's spend in one period (`mh_budget_period`): the durable counter the cap is
/// enforced against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetPeriod {
    pub tenant: String,
    pub period_start: DateTime<Utc>,
    pub period_end: DateTime<Utc>,
    /// Settled spend, micro-USD. It includes `expired_micro_usd`.
    pub spent_micro_usd: i64,
    /// Of it: reservations never settled (a process died between the call and its
    /// settlement), charged in full when they lapsed.
    pub expired_micro_usd: i64,
    /// The period's open reservations, micro-USD, read in one statement with what is spent: a
    /// settlement moves an amount from here to there, and two reads would miss it or count it
    /// twice. Not a column: 0 in a row the store reads for its own decisions.
    #[serde(default)]
    pub reserved_micro_usd: i64,
    pub calls: i64,
    pub unpriced_calls: i64,
    pub failed_calls: i64,
    pub refused_calls: i64,
    pub soft_at: Option<DateTime<Utc>>,
    pub deferred_at: Option<DateTime<Utc>>,
    pub lowered_at: Option<DateTime<Utc>>,
    pub capped_at: Option<DateTime<Utc>>,
    pub quota_at: Option<DateTime<Utc>>,
}

impl BudgetPeriod {
    pub fn empty(tenant: &str, start: DateTime<Utc>, end: DateTime<Utc>) -> BudgetPeriod {
        BudgetPeriod {
            tenant: tenant.into(),
            period_start: start,
            period_end: end,
            spent_micro_usd: 0,
            expired_micro_usd: 0,
            reserved_micro_usd: 0,
            calls: 0,
            unpriced_calls: 0,
            failed_calls: 0,
            refused_calls: 0,
            soft_at: None,
            deferred_at: None,
            lowered_at: None,
            capped_at: None,
            quota_at: None,
        }
    }

    pub fn marked(&self, m: Mark) -> Option<DateTime<Utc>> {
        match m {
            Mark::Soft => self.soft_at,
            Mark::Deferred => self.deferred_at,
            Mark::Lowered => self.lowered_at,
            Mark::Capped => self.capped_at,
            Mark::Quota => self.quota_at,
        }
    }
}

/// How much of the cap a kind of work may use (ECON-06: consolidation is deferred first, then
/// the extraction tier is lowered, then nothing is spent).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkClass {
    /// Background work that can wait for the next period: allowed below the soft threshold.
    Deferrable,
    /// A large model where a small one will do: allowed below `lower_tier_pct`.
    LargeTier,
    /// Everything else that spends: allowed up to the cap.
    Required,
}

/// Work that spends on a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    /// Scheduled consolidation of old episodic memory (the next part of G25 asks
    /// [`crate::Engine::budget_allows`] before each batch).
    Consolidation,
    /// Fact extraction from a stored session; `large` is the escalation to the large model.
    Extraction { large: bool },
    /// The write gate's statement classifier, when a model reads statements.
    Classification { large: bool },
    /// Work of an extension of the server, asked for by a person who waits for it; `purpose` is
    /// what the usage report calls it. It stops at the soft threshold, as background work does.
    Extension { purpose: &'static str },
}

impl Work {
    pub fn purpose(&self) -> &'static str {
        match self {
            Work::Consolidation => "consolidation",
            Work::Extraction { .. } => "enrichment",
            Work::Classification { .. } => "classification",
            Work::Extension { purpose } => purpose,
        }
    }

    pub fn tier(&self) -> &'static str {
        match self {
            Work::Extraction { large: true } | Work::Classification { large: true } => "large",
            _ => "small",
        }
    }

    pub fn class(&self) -> WorkClass {
        match self {
            // An extension's work may be asked for again and again, and no memory waits for it: it
            // leaves the last of the cap to extraction and classification.
            Work::Consolidation | Work::Extension { .. } => WorkClass::Deferrable,
            Work::Extraction { large: true } | Work::Classification { large: true } => WorkClass::LargeTier,
            _ => WorkClass::Required,
        }
    }
}

/// Why the budget refused a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RefusalKind {
    /// Deferrable work, at or past the soft threshold.
    Deferred,
    /// A large model, at or past `lower_tier_pct`.
    TierLowered,
    /// The call does not fit under the hard cap.
    Cap,
    /// The budget could not be read or the reservation not written: no call is made.
    Unavailable,
}

impl RefusalKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            RefusalKind::Deferred => "deferred",
            RefusalKind::TierLowered => "tier_lowered",
            RefusalKind::Cap => "cap",
            RefusalKind::Unavailable => "unavailable",
        }
    }
}

/// A reservation asked of the store ([`Store::budget_reserve`]). The store reads the tenant's
/// budget, its period row and its open reservations inside the transaction that writes, and
/// decides with [`decide`]: nothing the caller read earlier takes part in the decision.
#[derive(Debug, Clone)]
pub struct ReserveRequest {
    pub id: Uuid,
    pub tenant: String,
    pub period_start: DateTime<Utc>,
    pub period_end: DateTime<Utc>,
    /// The largest cost the call can have, micro-USD.
    pub amount_micro_usd: i64,
    pub purpose: String,
    pub class: WorkClass,
    pub now: DateTime<Utc>,
    /// When the work the call belongs to began ([`Spender::began`]).
    pub began: DateTime<Utc>,
    /// When an unsettled reservation is charged in full and removed.
    pub expires_at: DateTime<Utc>,
    /// `[budgets] spend_usd` in micro-USD (0: none), for a tenant whose spend limit is `default`.
    pub default_cap_micro_usd: u64,
    pub soft_pct: u32,
    pub lower_tier_pct: u32,
    /// False to ask without reserving ([`crate::Engine::budget_allows`]): the decision and its
    /// marks are written, no reservation.
    pub hold: bool,
}

/// What the store answered.
#[derive(Debug, Clone, PartialEq)]
pub struct ReserveOutcome {
    pub granted: bool,
    pub refusal: Option<RefusalKind>,
    /// The tenant's cap in force, micro-USD; none when it has no limit.
    pub cap_micro_usd: Option<i64>,
    pub spent_micro_usd: i64,
    /// Open reservations, this one included when it was granted.
    pub reserved_micro_usd: i64,
    /// Marks set by this request (each written with its audit event).
    pub marked: Vec<Mark>,
    /// `updated_at` of the tenant's own budget this was decided on; none when it has none.
    pub budget_at: Option<DateTime<Utc>>,
}

/// The decision on one reservation, from what the store read under its lock.
#[derive(Debug, Clone)]
pub struct Decision {
    pub granted: bool,
    pub refusal: Option<RefusalKind>,
    pub cap_micro_usd: Option<i64>,
    /// Marks to set now (those the period row does not carry yet), each with its audit event.
    pub marks: Vec<(Mark, AuditEntry)>,
}

/// What a class of work may use of a cap, given in its request.
fn class_limit(req: &ReserveRequest, cap: i64) -> i64 {
    let soft = req.soft_pct.min(100);
    match req.class {
        WorkClass::Deferrable => share(cap, soft),
        WorkClass::LargeTier => share(cap, req.lower_tier_pct.clamp(soft, 100)),
        WorkClass::Required => cap,
    }
}

/// Whether a call of this request fits with `used` already spent and reserved. Deferrable work
/// and the large tier stop when their threshold is reached, not only when it would be passed:
/// at 80% consolidation waits, even for a call that costs nothing.
fn fits(req: &ReserveRequest, cap: i64, used: i64) -> bool {
    let limit = class_limit(req, cap);
    let after = used.saturating_add(req.amount_micro_usd.max(0));
    after <= limit && (matches!(req.class, WorkClass::Required) || used < limit)
}

/// How soon work is tried again that only calls in progress keep out: they settle in seconds,
/// and usually below what they reserved.
pub const RESERVED_RETRY: Duration = Duration::seconds(60);

/// Whether a refused call would fit if the calls in progress cost nothing: what refused it is
/// their reservations, not what is spent, so it need not wait for the next period.
fn only_reserved(req: &ReserveRequest, out: &ReserveOutcome) -> bool {
    out.cap_micro_usd.is_some_and(|cap| fits(req, cap, out.spent_micro_usd))
}

fn share(cap: i64, pct: u32) -> i64 {
    ((cap as i128 * pct.min(100) as i128) / 100) as i64
}

/// Decide a reservation. `reserved` is the sum of the tenant's open reservations of the period.
///
/// A call is granted when spend, open reservations and its own amount stay within the share
/// of the cap its class may use: the soft threshold for deferrable work, `lower_tier_pct` for
/// a large model, the whole cap for the rest. So settled and reserved spend never exceed the
/// cap, and what can exceed it is only what a call costs beyond its own reservation.
pub fn decide(req: &ReserveRequest, budget: Option<&TenantBudget>, period: &BudgetPeriod, reserved: i64) -> Decision {
    let cap = budget.map(|b| b.spend).unwrap_or_default().effective(req.default_cap_micro_usd).map(|c| i64::try_from(c).unwrap_or(i64::MAX));
    let Some(cap) = cap else { return Decision { granted: true, refusal: None, cap_micro_usd: None, marks: vec![] } };
    let soft = req.soft_pct.min(100);
    let lower = req.lower_tier_pct.clamp(soft, 100);
    let used = period.spent_micro_usd.saturating_add(reserved);
    let after = used.saturating_add(req.amount_micro_usd.max(0));
    let (refusal, mark) = match req.class {
        WorkClass::Deferrable => (RefusalKind::Deferred, Mark::Deferred),
        WorkClass::LargeTier => (RefusalKind::TierLowered, Mark::Lowered),
        WorkClass::Required => (RefusalKind::Cap, Mark::Capped),
    };
    let granted = fits(req, cap, used);
    let mut wanted = vec![];
    if !granted {
        wanted.push(mark);
    }
    if after >= share(cap, soft) || !granted {
        wanted.push(Mark::Soft);
    }
    let marks = wanted
        .into_iter()
        .filter(|m| period.marked(*m).is_none())
        .map(|m| {
            let audit = AuditEntry {
                actor: "budget".into(),
                action: m.action().into(),
                subject: None,
                memory_id: None,
                detail: json!({
                    "period_start": period.period_start, "period_end": period.period_end, "cap_micro_usd": cap,
                    "spent_micro_usd": period.spent_micro_usd, "reserved_micro_usd": reserved,
                    "asked_micro_usd": req.amount_micro_usd, "purpose": req.purpose, "soft_pct": soft, "lower_tier_pct": lower,
                }),
            };
            (m, audit)
        })
        .collect();
    Decision { granted, refusal: (!granted).then_some(refusal), cap_micro_usd: Some(cap), marks }
}

/// How a reservation ends.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Settlement {
    /// The call answered. `priced` is false when its cost is not known (none was reported, or
    /// no token count to price): the amount is then the reservation's, and the call is counted
    /// as unpriced.
    Spent { micro_usd: i64, priced: bool },
    /// The call failed before an answer: nothing is charged (what a provider bills for a
    /// request it did not answer is not known to the service; `docs/economics.md`).
    Failed,
    /// No request was made: nothing is charged and nothing counted.
    Unsent,
}

/// The audit event of reservations that lapsed unsettled and were charged in full
/// (`budget.reservation_expired`), written by the store in the transaction that charges them.
pub fn expired_audit(period_start: DateTime<Utc>, reservations: u64, micro_usd: i64) -> AuditEntry {
    AuditEntry {
        actor: "budget".into(),
        action: "budget.reservation_expired".into(),
        subject: None,
        memory_id: None,
        detail: json!({ "period_start": period_start, "reservations": reservations, "charged_micro_usd": micro_usd }),
    }
}

/// How long a lapsed reservation keeps its row: a settlement that comes late (a slow model, a
/// database that was away) still finds it, and the charge in full becomes the real cost.
pub const LAPSED_KEPT: Duration = Duration::days(1);

/// The audit event of a reservation settled after it had lapsed (`budget.reservation_settled_late`):
/// the charge in full was replaced by what the call cost.
pub fn late_audit(period_start: DateTime<Utc>, charged_micro_usd: i64, cost_micro_usd: i64) -> AuditEntry {
    AuditEntry {
        actor: "budget".into(),
        action: "budget.reservation_settled_late".into(),
        subject: None,
        memory_id: None,
        detail: json!({ "period_start": period_start, "charged_micro_usd": charged_micro_usd, "cost_micro_usd": cost_micro_usd }),
    }
}

/// The length of a budget period (`[budgets] period`). Periods are in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PeriodKind {
    /// A calendar month.
    #[default]
    Month,
    /// Monday to Sunday.
    Week,
    Day,
}

impl PeriodKind {
    /// The period `now` falls in: its first instant and the first instant of the next.
    pub fn bounds(&self, now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
        let day = now.date_naive();
        let at = |d: chrono::NaiveDate| Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0).expect("midnight"));
        match self {
            PeriodKind::Day => (at(day), at(day + Duration::days(1))),
            PeriodKind::Week => {
                let monday = day - Duration::days(day.weekday().num_days_from_monday() as i64);
                (at(monday), at(monday + Duration::days(7)))
            }
            PeriodKind::Month => {
                let first = day.with_day(1).expect("the first of a month");
                let next = if first.month() == 12 { first.with_year(first.year() + 1).and_then(|d| d.with_month(1)) } else { first.with_month(first.month() + 1) };
                (at(first), at(next.expect("the first of the next month")))
            }
        }
    }
}

/// USD as whole micro-USD, rounded up: a cost is never rounded down to nothing.
pub fn micro_usd(usd: f64) -> i64 {
    if !usd.is_finite() || usd <= 0.0 {
        return 0;
    }
    // Rounded to a billionth first: 0.001 * 1e6 is 1000.0000000000001 in floating point.
    ((usd * 1e9).round() / 1e3).ceil().min(i64::MAX as f64) as i64
}

pub fn usd(micro: i64) -> f64 {
    micro as f64 / 1e6
}

/// What a model charges, where it is known before the call (`ChatModel::pricing`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pricing {
    pub input_usd_per_mtok: f64,
    pub output_usd_per_mtok: f64,
    /// The most tokens an answer may have.
    pub max_output_tokens: u32,
    /// Bytes the adapter adds to the prompt it is given: configured fields of the request.
    pub added_input_bytes: u32,
}

impl Pricing {
    /// A call that costs nothing by itself: a subscription covers it.
    pub const COVERED: Pricing = Pricing { input_usd_per_mtok: 0.0, output_usd_per_mtok: 0.0, max_output_tokens: 0, added_input_bytes: 0 };
}

/// The largest cost of one call, micro-USD: what is reserved for it.
///
/// With a price, the prompt is counted at one token per byte (a token is at least a byte, so
/// this is never under) plus a margin for the message framing, and the answer at its token
/// limit. Without one, `unpriced_call_usd`.
pub fn reservation_for(pricing: Option<Pricing>, system: &str, user: &str, unpriced_call_usd: f64) -> i64 {
    match pricing {
        Some(p) => {
            let input = (system.len() + user.len() + 64) as f64 + p.added_input_bytes as f64;
            micro_usd((input * p.input_usd_per_mtok + p.max_output_tokens as f64 * p.output_usd_per_mtok) / 1e6).max(1)
        }
        None => micro_usd(unpriced_call_usd).max(1),
    }
}

/// The tenant an evaluation's scratch tenant belongs to: a replay's model spend is its
/// owner's. Any other tenant is its own.
pub fn owner_of(tenant: &str) -> &str {
    tenant.split(crate::eval::SCRATCH_MARK).next().unwrap_or(tenant)
}

pub fn is_scratch(tenant: &str) -> bool {
    tenant.contains(crate::eval::SCRATCH_MARK)
}

/// The start of the hour `t` falls in.
pub fn bucket_of(t: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp(t.timestamp().div_euclid(3600) * 3600, 0).unwrap_or(t)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct MeterKey {
    tenant: String,
    principal: String,
    bucket: i64,
    metric: &'static str,
    name: String,
    detail: String,
}

/// What a tenant stores as this process last read it, with what it has admitted since.
#[derive(Debug, Clone)]
struct QuotaSeen {
    at: std::time::Instant,
    max_records: Option<u64>,
    max_bytes: Option<u64>,
    records: u64,
    bytes: u64,
    /// When the tenant's budget was last changed (0: it has none of its own).
    budget_at: i64,
}

impl QuotaSeen {
    /// The quota that is reached: what is counted, how much there is, and the limit.
    fn over(&self) -> Option<(&'static str, u64, u64)> {
        match (self.max_records, self.max_bytes) {
            (Some(max), _) if self.records >= max => Some(("records", self.records, max)),
            (_, Some(max)) if self.bytes >= max => Some(("bytes", self.bytes, max)),
            _ => None,
        }
    }
}

/// The numbers of one recall, for the meter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecallNumbers {
    /// Tokens of what the recall returned.
    pub tokens_injected: u64,
    /// Tokens of the material the returned memories stand for ([`recall_numbers`]).
    pub source_tokens: u64,
    pub tokens_avoided: u64,
    /// The estimate was cut at the cap.
    pub capped: bool,
    pub turn_avoided: bool,
}

/// One returned memory, as the estimate reads it.
#[derive(Debug, Clone, Copy)]
pub struct Returned<'a> {
    /// Tokens of its content, as injected.
    pub tokens: u64,
    /// `metadata.source_tokens` of a fact enrichment derived: the tokens of the rounds it cites.
    pub source_tokens: Option<u64>,
    pub session: Option<&'a str>,
    pub committed: bool,
    pub created_at: DateTime<Utc>,
}

/// The estimates of one recall (ECON-01), from what the engine has in hand: no model and no
/// further statement.
///
/// **Tokens avoided** = tokens of the source material the returned memories stand for, minus
/// the tokens injected, floored at 0 and cut at `cap`. A derived fact stands for the rounds
/// it cites (`source_tokens`, written when the fact was extracted); of several facts of one
/// session only the largest is counted, since they may cite the same rounds. Any other memory
/// stands for itself, so it adds nothing.
///
/// **A turn avoided** = the recall returned at least one committed memory that the caller did
/// not write in the session the recall runs in: one of another session when the recall names
/// its session, else one older than `min_age_secs`.
pub fn recall_numbers(returned: &[Returned<'_>], recall_session: Option<&str>, now: DateTime<Utc>, cap: u64, min_age_secs: u64) -> RecallNumbers {
    let tokens_injected: u64 = returned.iter().map(|r| r.tokens).sum();
    let mut per_session: BTreeMap<&str, u64> = BTreeMap::new();
    let mut source_tokens = 0u64;
    for r in returned {
        match (r.source_tokens, r.session) {
            // Never less than the fact itself: a fact longer than its rounds stands for itself.
            (Some(s), Some(session)) => {
                let e = per_session.entry(session).or_default();
                *e = (*e).max(s.max(r.tokens));
            }
            (Some(s), None) => source_tokens += s.max(r.tokens),
            (None, _) => source_tokens += r.tokens,
        }
    }
    // The facts of a session count once, at the largest; the session's other facts were
    // injected too, so their own tokens are part of what the material is compared with.
    source_tokens += per_session.values().sum::<u64>();
    let raw = source_tokens.saturating_sub(tokens_injected);
    let turn_avoided = returned.iter().any(|r| {
        r.committed
            && match recall_session {
                Some(s) => r.session != Some(s),
                None => (now - r.created_at).num_seconds() >= min_age_secs as i64,
            }
    });
    RecallNumbers { tokens_injected, source_tokens, tokens_avoided: raw.min(cap), capped: raw > cap, turn_avoided }
}

/// What a flush did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlushReport {
    pub rows: usize,
    pub tenants: usize,
    /// Reservations that had lapsed unsettled and were charged in full.
    pub expired_reservations: u64,
}

/// Tenant, period start and the budget's `updated_at` (0: none) of a quota refusal this
/// process has audited.
type QuotaMarkKey = (String, i64, i64);

/// Counting what a tenant stores reads all its records, so an hour's sample is renewed this
/// often at most, not at every flush.
const SAMPLE_EVERY: std::time::Duration = std::time::Duration::from_secs(300);

/// The erasures this process has carried out, to tell work that began before one.
#[derive(Debug, Default)]
struct Erased {
    /// Each tenant's last erasure.
    at: HashMap<String, std::time::Instant>,
    /// The latest erasure taken off the list. Which tenant it was is no longer known, so work
    /// that began before it is not counted for any: only work under way for a day is that old.
    before: Option<std::time::Instant>,
}

impl Erased {
    fn covers(&self, tenant: &str, began: std::time::Instant) -> bool {
        self.before.is_some_and(|at| began <= at) || self.at.get(tenant).is_some_and(|at| began <= *at)
    }

    /// Take erasures older than `keep` off the list.
    fn prune(&mut self, keep: std::time::Duration) {
        let before = &mut self.before;
        self.at.retain(|_, at| {
            let listed = at.elapsed() < keep;
            if !listed {
                *before = (*before).max(Some(*at));
            }
            listed
        });
    }
}

/// The meter of one process: counts in memory between two flushes.
pub struct Meter {
    pending: Mutex<HashMap<MeterKey, i64>>,
    /// Counters a flush has taken and not written yet. They count against `usage.max_pending`,
    /// since a flush that fails puts them back.
    in_flight: AtomicUsize,
    /// Settlements the store did not take, with what the call really cost: tried again by each
    /// flush. Until then the reservation stands.
    unsettled: Mutex<HashMap<Uuid, Settlement>>,
    /// Counts refused at `usage.max_pending` since the process started.
    dropped: AtomicU64,
    /// When this process last erased a tenant. Work that began before it is not counted
    /// afterwards: its counts would bring rows of an erased tenant back. Changed under the lock
    /// of `pending`.
    erased: Mutex<Erased>,
    quota: Mutex<HashMap<String, QuotaSeen>>,
    /// How often an entry of `quota` was taken out because it no longer holds. Changed under
    /// its lock, so that a read that began before a change does not put the old limits back.
    quota_dropped: AtomicU64,
    /// Marks this process has already written this period, so a refused write does not ask
    /// the store again.
    /// The third part is the budget's `updated_at`: a changed budget is a new occasion, also
    /// when another process changed it.
    marked: Mutex<HashSet<QuotaMarkKey>>,
    /// When each tenant's storage was last sampled by this process, and for which hour.
    sampled: Mutex<HashMap<String, (DateTime<Utc>, std::time::Instant)>>,
    /// One flush at a time: two would sample the storage twice and interleave their retries.
    flushing: tokio::sync::Mutex<()>,
}

impl Default for Meter {
    fn default() -> Self {
        Meter {
            pending: Default::default(),
            in_flight: AtomicUsize::new(0),
            unsettled: Default::default(),
            dropped: AtomicU64::new(0),
            erased: Default::default(),
            quota: Default::default(),
            quota_dropped: AtomicU64::new(0),
            marked: Default::default(),
            sampled: Default::default(),
            flushing: tokio::sync::Mutex::new(()),
        }
    }
}

impl Meter {
    /// Add to one counter of the current hour. A lock and a map entry: no store write.
    ///
    /// At `max_pending` distinct counters (a store that has refused flushes for long), a
    /// count for a counter not yet in the map is dropped and counted in
    /// `memhouse_usage_dropped_total`; counters already in the map keep adding, so memory
    /// stays bounded and the loss is said.
    ///
    /// `began` is when the work that is counted began: a count of work from before the tenant's
    /// erasure is not taken.
    pub fn add(&self, max_pending: usize, began: std::time::Instant, who: (&str, &str), metric: &'static str, what: (&str, &str), value: i64) {
        if value == 0 {
            return;
        }
        let key = MeterKey {
            tenant: who.0.to_string(),
            principal: who.1.to_string(),
            bucket: Utc::now().timestamp().div_euclid(3600) * 3600,
            metric,
            name: what.0.to_string(),
            detail: what.1.to_string(),
        };
        let mut p = self.pending.lock().expect("meter");
        if self.erased.lock().expect("erased").covers(who.0, began) {
            return;
        }
        if p.len() + self.in_flight.load(Ordering::Relaxed) >= max_pending.max(1) && !p.contains_key(&key) {
            drop(p);
            self.dropped.fetch_add(1, Ordering::Relaxed);
            crate::metrics::inc("memhouse_usage_dropped_total", &[], 1.0);
            return;
        }
        *p.entry(key).or_default() += value;
    }

    /// Counts dropped at the bound since the process started.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Counters waiting for the next flush.
    pub fn pending(&self) -> usize {
        self.pending.lock().expect("meter").len()
    }

    /// Whether something counted here is not in the store yet: waiting for a flush, or taken by
    /// one that has not ended.
    pub fn unwritten(&self) -> bool {
        // Both numbers under the one lock that moves counters between them: read one after the
        // other, a flush that puts its batch back in between would show neither.
        let counters = {
            let p = self.pending.lock().expect("meter");
            p.len() + self.in_flight.load(Ordering::Relaxed)
        };
        counters > 0 || !self.unsettled.lock().expect("unsettled").is_empty()
    }

    /// Wait for a flush in progress, and hold off the next one for as long as the guard lives.
    /// A tenant's erasure holds it, so that no flush writes back what the erasure removes; a
    /// shutdown holds it while it ends the flush timer.
    pub async fn quiet(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.flushing.lock().await
    }

    /// Forget what is pending for a tenant (its erasure: nothing of it is written afterwards
    /// by this process, as long as the caller holds [`Self::quiet`] from before the deletion).
    /// Work of the tenant that is still under way is not counted when it ends.
    pub fn forget_tenant(&self, tenant: &str) {
        {
            let mut p = self.pending.lock().expect("meter");
            p.retain(|k, _| k.tenant != tenant);
            let mut erased = self.erased.lock().expect("erased");
            erased.prune(std::time::Duration::from_secs(86_400));
            erased.at.insert(tenant.to_string(), std::time::Instant::now());
        }
        self.drop_quota(tenant);
        self.marked.lock().expect("marked").retain(|(t, _, _)| t != tenant);
        self.sampled.lock().expect("sampled").remove(tenant);
    }

    /// What this process has read of the tenant's quota no longer holds.
    fn drop_quota(&self, tenant: &str) {
        let mut quota = self.quota.lock().expect("quota");
        quota.remove(tenant);
        self.quota_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Keep what a read of the store that began at `drops` found, with the write admitted on
    /// it. False when an entry was dropped since: the read may be older than the change.
    fn keep_quota(&self, tenant: &str, drops: u64, q: QuotaSeen, records: u64, bytes: u64) -> bool {
        let mut quota = self.quota.lock().expect("quota");
        if self.quota_dropped.load(Ordering::Relaxed) != drops {
            return false;
        }
        // Another write may have read the store since this one began, and others may have
        // been admitted on what it read: that count stands, and this write adds to it.
        let seen = quota.entry(tenant.to_string()).or_insert_with(|| q.clone());
        if seen.at < q.at {
            *seen = q;
        }
        seen.records = seen.records.saturating_add(records);
        seen.bytes = seen.bytes.saturating_add(bytes);
        true
    }

    fn take(&self) -> Vec<UsageDelta> {
        let taken = {
            let mut p = self.pending.lock().expect("meter");
            self.in_flight.store(p.len(), Ordering::Relaxed);
            std::mem::take(&mut *p)
        };
        let mut rows: Vec<(MeterKey, i64)> = taken.into_iter().collect();
        rows.sort();
        rows.into_iter()
            .map(|(k, value)| UsageDelta {
                tenant: k.tenant,
                principal: k.principal,
                bucket: DateTime::from_timestamp(k.bucket, 0).unwrap_or_default(),
                metric: k.metric.to_string(),
                name: k.name,
                detail: k.detail,
                value,
            })
            .collect()
    }

    fn put_back(&self, rows: &[UsageDelta]) {
        let mut p = self.pending.lock().expect("meter");
        for r in rows {
            // The metric names are the constants of [`metric`]: a row read back is one of them.
            let Some(metric) = METRICS.iter().find(|m| **m == r.metric) else { continue };
            *p.entry(MeterKey {
                tenant: r.tenant.clone(),
                principal: r.principal.clone(),
                bucket: r.bucket.timestamp(),
                metric,
                name: r.name.clone(),
                detail: r.detail.clone(),
            })
            .or_default() += r.value;
        }
        self.in_flight.store(0, Ordering::Relaxed);
    }

    /// Settle again what the store did not take.
    async fn settle_again(&self, store: &Arc<dyn Store>) {
        let waiting: Vec<(Uuid, Settlement)> = self.unsettled.lock().expect("unsettled").iter().map(|(id, how)| (*id, *how)).collect();
        for (id, how) in waiting {
            match store.budget_settle(id, how).await {
                Ok(done) => {
                    self.unsettled.lock().expect("unsettled").remove(&id);
                    // Nothing is left to settle against, so another try would find the same.
                    if !done {
                        reservation_gone(how);
                    }
                }
                Err(e) => {
                    tracing::warn!("budget: {} call(s) are still not settled ({e:#})", self.unsettled.lock().expect("unsettled").len());
                    return;
                }
            }
        }
    }

    /// Write what is pending to the store, with a storage sample of each tenant that has
    /// counts, and charge reservations that lapsed. A flush that fails keeps its counts for
    /// the next one.
    pub async fn flush(&self, store: &Arc<dyn Store>, cfg: &Config) -> anyhow::Result<FlushReport> {
        let _one = self.flushing.lock().await;
        let now = Utc::now();
        // Before reservations are charged in full for want of a settlement.
        self.settle_again(store).await;
        let mut batch = Batch { meter: self, rows: self.take(), writing: false, ended: false };
        let rows = &batch.rows;
        let tenants: Vec<String> = rows.iter().map(|r| r.tenant.clone()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        let mut samples = vec![];
        for t in &tenants {
            let due = self.sampled.lock().expect("sampled").get(t).is_none_or(|(hour, when)| *hour != bucket_of(now) || when.elapsed() >= SAMPLE_EVERY);
            if !due {
                continue;
            }
            // A sample that cannot be taken is left out; the counts are still written.
            match store.tenant_storage(t).await {
                Ok((records, bytes)) => samples.push(StorageSample { tenant: t.clone(), bucket: bucket_of(now), records, bytes, sampled_at: now }),
                Err(e) => tracing::warn!("usage meter: storage of a tenant was not sampled: {e:#}"),
            }
        }
        if !rows.is_empty() || !samples.is_empty() {
            batch.writing = true;
            let wrote = store.usage_add(&batch.rows, &samples).await;
            batch.ended = true;
            if let Err(e) = wrote {
                self.put_back(&batch.rows);
                crate::metrics::inc("memhouse_usage_flush_total", &[("outcome", "error")], 1.0);
                return Err(e.context("usage meter: the flush failed; its counts are kept for the next one"));
            }
        }
        batch.ended = true;
        self.in_flight.store(0, Ordering::Relaxed);
        {
            let mut sampled = self.sampled.lock().expect("sampled");
            // One of an hour that has passed decides nothing any more.
            sampled.retain(|_, (hour, _)| *hour == bucket_of(now));
            sampled.extend(samples.iter().map(|s| (s.tenant.clone(), (s.bucket, std::time::Instant::now()))));
        }
        crate::metrics::inc("memhouse_usage_flush_total", &[("outcome", "ok")], 1.0);
        let expired = store.budget_expire(now).await?;
        if expired > 0 {
            tracing::warn!("budget: {expired} reservation(s) were never settled and were charged in full");
            crate::metrics::inc("memhouse_budget_reservations_expired_total", &[], expired as f64);
        }
        // Tenant-free gauges (bounded cardinality): how many tenants are past each stage.
        let (start, _) = cfg.budgets.period.bounds(now);
        if let Ok((soft, lowered, capped, quota)) = stage_counts(store, &cfg.budgets, start).await {
            crate::metrics::set("memhouse_budget_tenants", &[("stage", "soft")], soft as f64);
            crate::metrics::set("memhouse_budget_tenants", &[("stage", "lowered")], lowered as f64);
            crate::metrics::set("memhouse_budget_tenants", &[("stage", "capped")], capped as f64);
            crate::metrics::set("memhouse_budget_tenants", &[("stage", "quota")], quota as f64);
        }
        Ok(FlushReport { rows: batch.rows.len(), tenants: tenants.len(), expired_reservations: expired })
    }

    /// True the first time this process refuses a write at this quota in this period.
    fn first_refusal(&self, key: &QuotaMarkKey) -> bool {
        let mut marked = self.marked.lock().expect("marked");
        if marked.contains(key) {
            return false;
        }
        // The tenant's earlier periods and budgets are not asked about again.
        marked.retain(|(t, _, _)| *t != key.0);
        marked.insert(key.clone())
    }

    /// Admit a write on what this process last read, if that is fresh and has room: checked
    /// and added under one lock, so writes at the same time each count.
    fn admit(&self, tenant: &str, fresh: std::time::Duration, records: u64, bytes: u64) -> bool {
        let mut quota = self.quota.lock().expect("quota");
        match quota.get_mut(tenant).filter(|q| q.at.elapsed() < fresh && q.over().is_none()) {
            Some(q) => {
                q.records = q.records.saturating_add(records);
                q.bytes = q.bytes.saturating_add(bytes);
                true
            }
            None => false,
        }
    }
}

/// A settlement on its way to the store: kept for the next flush unless the store answered.
struct Unsettled<'a> {
    meter: &'a Meter,
    id: Uuid,
    how: Settlement,
    ended: bool,
}

impl Drop for Unsettled<'_> {
    fn drop(&mut self) {
        if !self.ended {
            self.meter.unsettled.lock().expect("unsettled").insert(self.id, self.how);
        }
    }
}

/// Say that a call's cost could not be charged in the place of its reservation.
fn reservation_gone(how: Settlement) {
    tracing::warn!(
        "budget: a call's reservation was gone when it was settled ({how:?}): an earlier try had settled it after all, its tenant was erased, or it had lapsed more than a day ago and stays charged at what was reserved"
    );
}

/// The counters a flush has taken, until it has written them or put them back. A flush that is
/// cancelled before it writes puts them back too. Cancelled while it writes, it cannot know
/// whether the write was committed: the counts are given up and said, never counted twice.
struct Batch<'a> {
    meter: &'a Meter,
    rows: Vec<UsageDelta>,
    writing: bool,
    ended: bool,
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        if !self.writing {
            return self.meter.put_back(&self.rows);
        }
        self.meter.in_flight.store(0, Ordering::Relaxed);
        self.meter.dropped.fetch_add(self.rows.len() as u64, Ordering::Relaxed);
        crate::metrics::inc("memhouse_usage_dropped_total", &[], self.rows.len() as f64);
        tracing::warn!("usage meter: a flush was cancelled while it wrote; {} counter(s) may not be stored", self.rows.len());
    }
}

const METRICS: [&str; 14] = [
    metric::OP,
    metric::MODEL_CALLS,
    metric::MODEL_INPUT_TOKENS,
    metric::MODEL_OUTPUT_TOKENS,
    metric::MODEL_COST,
    metric::MODEL_UNPRICED,
    metric::MODEL_FAILED,
    metric::MODEL_REFUSED,
    metric::RECALLS,
    metric::TOKENS_INJECTED,
    metric::SOURCE_TOKENS,
    metric::TOKENS_AVOIDED,
    metric::AVOIDED_CAPPED,
    metric::TURNS_AVOIDED,
];

/// Tenants past the soft threshold, with the tier lowered, at the cap, and at a storage quota
/// in the period that starts at `start`: by what is spent and reserved now, as the gate reads
/// it, and by what is stored now, not by the marks. A tenant's storage is counted here only
/// when a write of it was refused in the period.
async fn stage_counts(store: &Arc<dyn Store>, cfg: &BudgetsConfig, start: DateTime<Utc>) -> anyhow::Result<(u64, u64, u64, u64)> {
    let budgets: HashMap<String, TenantBudget> = store.budgets().await?.into_iter().map(|b| (b.tenant.clone(), b)).collect();
    let (mut soft, mut lowered, mut capped, mut quota) = (0, 0, 0, 0);
    for p in store.budget_periods(start).await? {
        let own = budgets.get(&p.tenant);
        if p.quota_at.is_some() {
            let max_records = own.map(|b| b.records).unwrap_or_default().effective(cfg.max_records);
            let max_bytes = own.map(|b| b.bytes).unwrap_or_default().effective(cfg.max_bytes);
            let (records, bytes) = store.tenant_storage(&p.tenant).await?;
            quota += over_quota(max_records, max_bytes, records, bytes) as u64;
        }
        let limit = own.map(|b| b.spend).unwrap_or_default();
        let Some(cap) = limit.effective(micro_usd(cfg.spend_usd) as u64).map(|c| c as i64) else { continue };
        let used = p.spent_micro_usd.saturating_add(p.reserved_micro_usd);
        let stage = Stage::of(used, cap, cfg.soft_pct, cfg.lower_tier_pct);
        soft += (stage >= Stage::Soft) as u64;
        lowered += (stage >= Stage::Lowered) as u64;
        capped += (stage >= Stage::Capped) as u64;
    }
    Ok((soft, lowered, capped, quota))
}

/// The end of what a window that ends at `to` counts: its last hour is counted whole, as far as
/// it has passed.
fn covered_to(to: DateTime<Utc>, now: DateTime<Utc>) -> DateTime<Utc> {
    let hour = bucket_of(to);
    if hour == to {
        to
    } else {
        (hour + Duration::hours(1)).min(now).max(to)
    }
}

fn over_quota(max_records: Option<u64>, max_bytes: Option<u64>, records: i64, bytes: i64) -> bool {
    max_records.is_some_and(|m| records.max(0) as u64 >= m) || max_bytes.is_some_and(|m| bytes.max(0) as u64 >= m)
}

/// Where a tenant's spend stands in its period.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Normal,
    /// At or past the soft threshold: deferrable work waits for the next period.
    Soft,
    /// At or past `lower_tier_pct`: the large model is not used.
    Lowered,
    /// At the cap: no model is called for the tenant.
    Capped,
}

impl Stage {
    pub fn of(used_micro_usd: i64, cap: i64, soft_pct: u32, lower_tier_pct: u32) -> Stage {
        let soft = soft_pct.min(100);
        let lower = lower_tier_pct.clamp(soft, 100);
        if used_micro_usd >= cap {
            Stage::Capped
        } else if used_micro_usd >= share(cap, lower) {
            Stage::Lowered
        } else if used_micro_usd >= share(cap, soft) {
            Stage::Soft
        } else {
            Stage::Normal
        }
    }
}

/// Who a model call is for, and whether it may still be made.
#[derive(Clone, Copy)]
pub struct Spender<'a> {
    pub tenant: &'a str,
    /// The principal that asked, or the background work's name.
    pub principal: &'a str,
    /// When the work the call belongs to began, which may be well before the call. The call of
    /// work from before the tenant's erasure is not counted ([`Meter::add`]).
    pub began: std::time::Instant,
    /// Asked before each request: what the text was taken from may be erased by then.
    pub may: &'a dyn crate::traits::MaySend,
}

/// A refused call.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct Refusal {
    pub kind: RefusalKind,
    pub message: String,
    /// When to ask again: at the end of the period, or after [`RESERVED_RETRY`] when only the
    /// reservations of calls in progress were in the way.
    pub until: DateTime<Utc>,
    /// [`ReserveOutcome::budget_at`]: work that is put back to wait says which budget refused it.
    pub budget_at: Option<DateTime<Utc>>,
}

impl Refusal {
    /// The refusal as the error of a request that needed the call: `budget_exceeded`, or
    /// `unavailable` when the budget could not be read.
    pub fn coded(&self) -> anyhow::Error {
        match self.kind {
            RefusalKind::Unavailable => crate::error::unavailable(&self.message),
            _ => crate::error::budget_exceeded(&self.message),
        }
    }
}

/// The result of asking for a model call.
#[derive(Debug)]
pub enum ModelCall {
    Done {
        answer: String,
        usage: LlmUsage,
        /// Whether the cost in `usage` is one: false when none is known, and when it is a
        /// configured price times no token count.
        priced: bool,
    },
    /// No call was made.
    Refused(Refusal),
}

/// The one way to a chat model (ECON-06): reserve, call, settle, meter.
#[derive(Clone)]
pub struct ModelGate {
    pub store: Arc<dyn Store>,
    pub meter: Arc<Meter>,
    pub cfg: Arc<Config>,
}

impl ModelGate {
    /// `began` is when the work of a call began; without it the budget is only asked.
    fn request(&self, tenant: &str, work: Work, amount: i64, began: Option<std::time::Instant>) -> ReserveRequest {
        let b = &self.cfg.budgets;
        let now = Utc::now();
        let (period_start, period_end) = b.period.bounds(now);
        ReserveRequest {
            id: Uuid::new_v4(),
            tenant: tenant.to_string(),
            period_start,
            period_end,
            amount_micro_usd: amount,
            purpose: work.purpose().into(),
            class: work.class(),
            now,
            began: began.and_then(|t| Duration::from_std(t.elapsed()).ok()).map_or(now, |ago| now - ago),
            expires_at: now + Duration::seconds(b.reservation_timeout_secs.max(1) as i64),
            default_cap_micro_usd: micro_usd(b.spend_usd) as u64,
            soft_pct: b.soft_pct,
            lower_tier_pct: b.lower_tier_pct,
            hold: began.is_some(),
        }
    }

    fn refusal(&self, kind: RefusalKind, req: &ReserveRequest, out: Option<&ReserveOutcome>, work: Work) -> Refusal {
        let state = out.map(|o| format!(" (${:.4} spent and ${:.4} reserved of ${:.4})", usd(o.spent_micro_usd), usd(o.reserved_micro_usd), usd(o.cap_micro_usd.unwrap_or(0))));
        let state = state.unwrap_or_default();
        let soon = out.is_some_and(|o| only_reserved(req, o)).then(|| (req.now + RESERVED_RETRY).min(req.period_end));
        let message = match kind {
            _ if soon.is_some() => format!("calls in progress hold the rest of the tenant's model budget{state}: {} is tried again when they have ended", work.purpose()),
            RefusalKind::Cap => format!(
                "the tenant's model budget for the period is used up{state}: no model is called for {} until {}",
                work.purpose(),
                req.period_end.format("%Y-%m-%d %H:%M UTC")
            ),
            RefusalKind::TierLowered => format!("the tenant's model budget is past {}%{state}: the large model is not used", req.lower_tier_pct),
            // The call's own reservation is what would cross the threshold.
            RefusalKind::Deferred if out.is_some_and(|o| o.spent_micro_usd + o.reserved_micro_usd < share(o.cap_micro_usd.unwrap_or(0), req.soft_pct.min(100))) => {
                format!(
                    "the tenant's model budget{state} has no room for {} under {}%, with ${:.4} set aside for the call: it waits for the next period",
                    work.purpose(),
                    req.soft_pct,
                    usd(req.amount_micro_usd)
                )
            }
            RefusalKind::Deferred => format!("the tenant's model budget is past {}%{state}: {} waits for the next period", req.soft_pct, work.purpose()),
            RefusalKind::Unavailable => "the tenant's budget could not be read, so no model is called".to_string(),
        };
        Refusal { kind, message, until: soon.unwrap_or(req.period_end), budget_at: out.and_then(|o| o.budget_at) }
    }

    fn refused(&self, who: &Spender<'_>, work: Work) {
        self.meter.add(self.cfg.usage.max_pending, who.began, (who.tenant, who.principal), metric::MODEL_REFUSED, (work.purpose(), work.tier()), 1);
        crate::metrics::inc("memhouse_budget_refusals_total", &[("purpose", work.purpose()), ("tier", work.tier())], 1.0);
    }

    /// End a reservation. When the store does not take it, the settlement is kept with the
    /// call's real cost and tried again by each flush: the reservation stands until then, and
    /// if this process dies first it is charged in full when it lapses.
    ///
    /// The same when this is cancelled while the store is asked (a shutdown that gives up on a
    /// worker): the final flush settles the call. Had the store done it after all, that try
    /// finds no reservation and charges nothing.
    async fn settle(&self, id: Uuid, how: Settlement) {
        let mut open = Unsettled { meter: &self.meter, id, how, ended: false };
        match self.store.budget_settle(id, how).await {
            Ok(true) => open.ended = true,
            Ok(false) => {
                open.ended = true;
                reservation_gone(how);
            }
            Err(e) => tracing::warn!("budget: a call was not settled ({e:#}); it is tried again with the next flush of the usage meter"),
        }
    }

    /// Whether work of this kind may start now (the seam consolidation asks before a batch).
    /// Nothing is reserved: each model call of the work still goes through [`Self::call`].
    /// A refusal is marked and audited once per period. An error reading the budget is a
    /// refusal.
    pub async fn allows(&self, tenant: &str, work: Work, estimated_cost_usd: f64) -> Result<(), Refusal> {
        let tenant = owner_of(tenant);
        let req = self.request(tenant, work, micro_usd(estimated_cost_usd), None);
        match self.store.budget_reserve(&req).await {
            Ok(o) if o.granted => Ok(()),
            Ok(o) => Err(self.refusal(o.refusal.unwrap_or(RefusalKind::Cap), &req, Some(&o), work)),
            Err(e) => {
                tracing::warn!("budget: could not be read ({e:#}); {} does not start", work.purpose());
                Err(self.refusal(RefusalKind::Unavailable, &req, None, work))
            }
        }
    }

    /// Ask `chat`, within the tenant's budget. `Ok(Refused)` when the budget does not allow
    /// the call or could not be read (no call was made); `Err` when the model failed, or when
    /// the text may not be sent any more.
    ///
    /// The overshoot bound: settled and reserved spend never exceed the cap, so the tenant's
    /// spend exceeds it by at most what calls in flight cost beyond their own reservations.
    /// With a configured price that is nothing (the reservation is the call's largest cost);
    /// with a cost only the provider reports it is that cost less `unpriced_call_usd`, per
    /// call in flight.
    pub async fn call(&self, who: &Spender<'_>, work: Work, chat: &Arc<dyn ChatModel>, system: &str, user: &str) -> anyhow::Result<ModelCall> {
        let who = Spender { tenant: owner_of(who.tenant), ..*who };
        let amount = reservation_for(chat.pricing(), system, user, self.cfg.budgets.unpriced_call_usd);
        let req = self.request(who.tenant, work, amount, Some(who.began));
        let out = match self.store.budget_reserve(&req).await {
            Ok(o) => o,
            Err(e) => {
                // Fail closed: a budget that cannot be read is not "no budget".
                tracing::warn!("budget: the reservation could not be written ({e:#}); no model call for {}", work.purpose());
                self.refused(&who, work);
                return Ok(ModelCall::Refused(self.refusal(RefusalKind::Unavailable, &req, None, work)));
            }
        };
        if !out.granted {
            self.refused(&who, work);
            return Ok(ModelCall::Refused(self.refusal(out.refusal.unwrap_or(RefusalKind::Cap), &req, Some(&out), work)));
        }
        let max = self.cfg.usage.max_pending;
        let count = |m: &'static str, v: i64| self.meter.add(max, who.began, (who.tenant, who.principal), m, (work.purpose(), work.tier()), v);
        // After the reservation, so that nothing is waited for between this and the request.
        if let Err(e) = who.may.check().await {
            count(metric::MODEL_REFUSED, 1);
            self.settle(req.id, Settlement::Unsent).await;
            return Err(e);
        }
        let (answer, usage) = match chat.chat_while(system, user, who.may).await {
            Ok(r) => r,
            Err(e) => {
                count(metric::MODEL_FAILED, 1);
                self.settle(req.id, Settlement::Failed).await;
                return Err(e);
            }
        };
        // An answer with no token count has a cost of nothing only if the provider said so: a
        // configured price times no tokens is not a cost, and an answer nobody counted must
        // not be one the cap never sees.
        let uncounted = usage.prompt_tokens + usage.completion_tokens == 0 && !usage.cost_reported;
        let cost = usage.cost_usd.filter(|_| !uncounted);
        let settlement = match cost {
            Some(c) => Settlement::Spent { micro_usd: micro_usd(c), priced: true },
            None => Settlement::Spent { micro_usd: amount, priced: false },
        };
        // Counted first: a call that was answered is one also when this is cancelled below.
        count(metric::MODEL_CALLS, 1);
        count(metric::MODEL_INPUT_TOKENS, usage.prompt_tokens as i64);
        count(metric::MODEL_OUTPUT_TOKENS, usage.completion_tokens as i64);
        match cost {
            Some(c) => count(metric::MODEL_COST, micro_usd(c)),
            None => count(metric::MODEL_UNPRICED, 1),
        }
        self.settle(req.id, settlement).await;
        Ok(ModelCall::Done { answer, usage, priced: cost.is_some() })
    }
}

/// Model spend of one purpose and tier in a usage report.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ModelSpend {
    /// `enrichment`, `classification` or `consolidation`; or the name an extension of the server
    /// gives its own calls.
    pub purpose: String,
    /// `small` or `large`.
    pub tier: String,
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// The cost of the calls that had one.
    pub cost_usd: f64,
    /// Calls whose cost is not known: it is not in `cost_usd`; the budget
    /// charged each at its reservation.
    pub unpriced_calls: u64,
    pub failed_calls: u64,
    /// Calls the budget refused: not made.
    pub refused_calls: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OpCount {
    pub op: String,
    /// `ok` or an error code.
    pub outcome: String,
    pub count: u64,
}

/// The inputs of the estimates, so a reader can recompute them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EstimateInputs {
    pub recalls: u64,
    pub tokens_injected: u64,
    /// Tokens of the material the returned memories stand for.
    pub source_tokens: u64,
    /// Recalls whose estimate was cut at `avoided_tokens_cap`.
    pub capped_recalls: u64,
    pub avoided_tokens_cap: u64,
    pub turn_min_age_secs: u64,
}

/// Estimated value (ECON-01). These are estimates from counts, not measurements: the
/// comparison with a no-memory holdout is ECON-02.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Estimates {
    /// Always `true`: the two numbers below are estimates.
    pub estimate: bool,
    /// Per recall: source tokens minus tokens injected, floored at 0, cut at the cap; summed.
    pub tokens_avoided: u64,
    /// Recalls that returned a committed memory from outside the recall's own session.
    pub turns_avoided: u64,
    pub inputs: EstimateInputs,
    pub method: String,
}

/// The counts of a tenant, or of one of its agents, in a window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageTotals {
    pub operations: Vec<OpCount>,
    pub model: Vec<ModelSpend>,
    /// The sum of `model[].cost_usd`.
    pub model_cost_usd: f64,
    /// The sum of `model[].unpriced_calls`: when it is not 0, `model_cost_usd` is not the whole spend.
    pub unpriced_calls: u64,
    pub recalls: u64,
    pub tokens_injected: u64,
    pub estimates: Estimates,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AgentUsage {
    /// The principal, or the name of the background work (`enrich`).
    pub principal: String,
    #[serde(flatten)]
    pub totals: UsageTotals,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StorageUsage {
    pub records: i64,
    /// Bytes of the records' content, not the size of the database on disk.
    pub bytes: i64,
    pub sampled_at: DateTime<Utc>,
    /// `live` (read for this report) or `sample` (the last sample of the window).
    pub source: String,
}

/// The tenant's spend budget in the current period.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SpendState {
    /// The cap in USD; absent when the tenant has no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_usd: Option<f64>,
    /// Where the limit comes from: `tenant`, `default` or `unlimited`.
    pub limit_source: String,
    pub spent_usd: f64,
    /// Reserved for calls in flight.
    pub reserved_usd: f64,
    /// Of `spent_usd`: reservations never settled, charged in full.
    pub expired_usd: f64,
    /// Spent and reserved, as a percentage of the limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_pct: Option<f64>,
    pub soft_pct: u32,
    pub lower_tier_pct: u32,
    pub calls: u64,
    pub unpriced_calls: u64,
    pub failed_calls: u64,
    pub refused_calls: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct QuotaState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_records: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    pub records: i64,
    pub bytes: i64,
    /// New writes are refused now.
    pub exceeded: bool,
    /// When a write was first refused in this period.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused_since: Option<DateTime<Utc>>,
}

/// Budget and quota state of a tenant, now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BudgetState {
    pub period_start: DateTime<Utc>,
    pub period_end: DateTime<Utc>,
    pub spend: SpendState,
    pub stage: Stage,
    /// Since when deferrable work (consolidation) is deferred; absent when it is not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferring_since: Option<DateTime<Utc>>,
    /// Since when the large model is not used; absent when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lowered_since: Option<DateTime<Utc>>,
    /// Since when no model is called; absent when the cap is not reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capped_since: Option<DateTime<Utc>>,
    /// Extraction jobs waiting for the next period or for room under the storage quota.
    pub deferred_jobs: i64,
    pub quota: QuotaState,
}

/// What the report covers and what it cannot say.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageCoverage {
    /// Counts are kept per hour: the window is widened to whole hours, but not past now.
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    /// The first hour the meter has a count for this tenant; absent when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metered_since: Option<DateTime<Utc>>,
    /// Counts of the last `flush_secs` seconds of each process may not be in the report yet,
    /// and are lost if that process dies before its next flush.
    pub flush_secs: u64,
    pub notes: Vec<String>,
}

/// `GET /v1/usage` (ECON-01, ECON-06).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageReport {
    pub tenant: String,
    pub totals: UsageTotals,
    /// With `group_by=agent`: the same counts per principal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_agent: Option<Vec<AgentUsage>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageUsage>,
    pub budget: BudgetState,
    pub coverage: UsageCoverage,
}

/// What a usage report is asked for.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageQuery {
    /// Start of the window (RFC 3339); the start of the current budget period when left out.
    #[serde(default)]
    pub from: Option<DateTime<Utc>>,
    /// End of the window; now when left out.
    #[serde(default)]
    pub to: Option<DateTime<Utc>>,
    /// `agent` for the counts per principal as well.
    #[serde(default)]
    pub group_by: Option<String>,
}

const METHOD: &str = "tokens_avoided: per recall, max(0, source_tokens - tokens_injected), cut at avoided_tokens_cap, summed; source_tokens counts a fact derived by enrichment at the tokens of the rounds it cites (the largest of the facts of one session) and any other memory at its own tokens. turns_avoided: recalls that returned a committed memory of another session (when the recall names its session) or older than turn_min_age_secs (when it names none). Estimates from counts, not a measurement against a no-memory holdout.";

/// Meter rows summed over their hours: one per tenant, principal and counter, in that order.
pub fn summed(rows: Vec<UsageDelta>, from: DateTime<Utc>) -> Vec<UsageDelta> {
    let mut sums: BTreeMap<(String, String, String, String, String), i64> = BTreeMap::new();
    for r in rows {
        *sums.entry((r.tenant, r.principal, r.metric, r.name, r.detail)).or_default() += r.value;
    }
    sums.into_iter().map(|((tenant, principal, metric, name, detail), value)| UsageDelta { tenant, principal, bucket: from, metric, name, detail, value }).collect()
}

/// Sum meter rows into totals.
pub fn totals(rows: &[UsageDelta], cfg: &crate::config::UsageConfig) -> UsageTotals {
    let mut ops: BTreeMap<(String, String), u64> = BTreeMap::new();
    let mut model: BTreeMap<(String, String), ModelSpend> = BTreeMap::new();
    let mut t = UsageTotals::default();
    let mut cost_micro: BTreeMap<(String, String), i64> = BTreeMap::new();
    for r in rows {
        let v = r.value.max(0) as u64;
        let m = || (r.name.clone(), r.detail.clone());
        match r.metric.as_str() {
            metric::OP => *ops.entry(m()).or_default() += v,
            metric::MODEL_CALLS => model.entry(m()).or_default().calls += v,
            metric::MODEL_INPUT_TOKENS => model.entry(m()).or_default().input_tokens += v,
            metric::MODEL_OUTPUT_TOKENS => model.entry(m()).or_default().output_tokens += v,
            metric::MODEL_COST => {
                model.entry(m()).or_default();
                *cost_micro.entry(m()).or_default() += r.value;
            }
            metric::MODEL_UNPRICED => model.entry(m()).or_default().unpriced_calls += v,
            metric::MODEL_FAILED => model.entry(m()).or_default().failed_calls += v,
            metric::MODEL_REFUSED => model.entry(m()).or_default().refused_calls += v,
            metric::RECALLS => t.recalls += v,
            metric::TOKENS_INJECTED => t.tokens_injected += v,
            metric::SOURCE_TOKENS => t.estimates.inputs.source_tokens += v,
            metric::TOKENS_AVOIDED => t.estimates.tokens_avoided += v,
            metric::AVOIDED_CAPPED => t.estimates.inputs.capped_recalls += v,
            metric::TURNS_AVOIDED => t.estimates.turns_avoided += v,
            _ => {}
        }
    }
    t.operations = ops.into_iter().map(|((op, outcome), count)| OpCount { op, outcome, count }).collect();
    let mut total_micro = 0i64;
    t.model = model
        .into_iter()
        .map(|((purpose, tier), mut s)| {
            let micro = cost_micro.get(&(purpose.clone(), tier.clone())).copied().unwrap_or(0);
            total_micro += micro;
            s.cost_usd = usd(micro);
            s.purpose = purpose;
            s.tier = tier;
            s
        })
        .collect();
    t.model_cost_usd = usd(total_micro);
    t.unpriced_calls = t.model.iter().map(|m| m.unpriced_calls).sum();
    t.estimates.estimate = true;
    t.estimates.inputs.recalls = t.recalls;
    t.estimates.inputs.tokens_injected = t.tokens_injected;
    t.estimates.inputs.avoided_tokens_cap = cfg.avoided_tokens_cap;
    t.estimates.inputs.turn_min_age_secs = cfg.turn_min_age_secs;
    t.estimates.method = METHOD.to_string();
    t
}

/// The error of a write refused at the storage quota.
fn quota_refused(what: &str, used: u64, max: u64) -> anyhow::Error {
    crate::error::quota_exceeded(format!("the tenant's storage quota is reached ({used} of {max} {what}): new writes are refused until records are deleted or the quota is raised"))
}

impl crate::Engine {
    /// The gate every model call passes (ECON-06).
    pub fn model_gate(&self) -> ModelGate {
        ModelGate { store: self.store.clone(), meter: self.meter.clone(), cfg: self.cfg.clone() }
    }

    /// Whether this engine's operations on `tenant` are metered: not a replay's in its
    /// scratch tenant.
    pub(crate) fn metered(&self, tenant: &str) -> bool {
        self.cfg.usage.enabled && !is_scratch(tenant) && !self.preview
    }

    /// Count one operation of a principal (ECON-01), which began at `began`.
    pub(crate) fn meter_op(&self, began: std::time::Instant, tenant: &str, principal: &str, op: &'static str, outcome: &str) {
        if self.metered(tenant) {
            self.meter.add(self.cfg.usage.max_pending, began, (tenant, principal), metric::OP, (op, outcome), 1);
        }
    }

    /// Count one recall's tokens and estimates. It began at `began`.
    pub(crate) fn meter_recall(&self, began: std::time::Instant, tenant: &str, principal: &str, n: RecallNumbers) {
        if !self.metered(tenant) {
            return;
        }
        let add = |m: &'static str, v: u64| self.meter.add(self.cfg.usage.max_pending, began, (tenant, principal), m, ("", ""), v as i64);
        add(metric::RECALLS, 1);
        add(metric::TOKENS_INJECTED, n.tokens_injected);
        add(metric::SOURCE_TOKENS, n.source_tokens);
        add(metric::TOKENS_AVOIDED, n.tokens_avoided);
        add(metric::AVOIDED_CAPPED, n.capped as u64);
        add(metric::TURNS_AVOIDED, n.turn_avoided as u64);
    }

    /// Write the meter's pending counts to the store (`usage.flush_secs`, and at shutdown).
    pub async fn usage_flush(&self) -> anyhow::Result<FlushReport> {
        self.meter.flush(&self.store, &self.cfg).await
    }

    /// Whether work of this kind may start for the tenant now (ECON-06): the seam a
    /// deferrable job asks before it spends. An error reading the budget is a refusal.
    pub async fn budget_allows(&self, tenant: &str, work: Work, estimated_cost_usd: f64) -> Result<(), Refusal> {
        self.model_gate().allows(tenant, work, estimated_cost_usd).await
    }

    /// Change a tenant's budget or quotas: an operator's command, audited with who and why in
    /// the transaction that changes it (`budget.set`).
    pub async fn budget_set(&self, tenant: &str, spend: Option<Limit>, records: Option<Limit>, bytes: Option<Limit>, by: &str, reason: &str) -> anyhow::Result<TenantBudget> {
        if reason.trim().is_empty() {
            return Err(crate::error::invalid("a budget change needs a reason"));
        }
        if by.trim().is_empty() {
            return Err(crate::error::invalid("a budget change names who makes it"));
        }
        if is_scratch(tenant) || tenant.trim().is_empty() {
            return Err(crate::error::invalid("a budget is set for a tenant by its name"));
        }
        if spend.is_none() && records.is_none() && bytes.is_none() {
            return Err(crate::error::invalid("a budget change names at least one limit"));
        }
        let now = Utc::now();
        let change = BudgetChange {
            tenant: tenant.into(),
            spend,
            records,
            bytes,
            by: by.into(),
            reason: reason.trim().into(),
            at: now,
            period_start: self.cfg.budgets.period.bounds(now).0,
        };
        let b = self.store.budget_set(&change).await?;
        // This process sees the change at once; another sees it within `usage.flush_secs`.
        self.meter.drop_quota(tenant);
        self.meter.marked.lock().expect("marked").retain(|(t, _, _)| t != tenant);
        Ok(b)
    }

    /// Refuse a write when the tenant is at its storage quota (ECON-06). `records` and `bytes`
    /// are what the write would add, as far as the caller knows.
    ///
    /// The quota is checked against what the tenant stored when this process last read it
    /// (at most `usage.flush_secs` ago) plus what this process has admitted since, so the
    /// request path reads the store once per interval, not per write. What can exceed the
    /// quota is the last admitted request, those in flight when the store is read, the facts
    /// enrichment derives from sessions already stored, and what other processes admit within
    /// one interval. A store error here refuses
    /// the write (`unavailable`): a quota that cannot be read is not "no quota".
    pub(crate) async fn quota_check(&self, tenant: &str, principal: &str, records: u64, bytes: u64) -> anyhow::Result<()> {
        // A replay writes into a scratch tenant that is erased when it ends.
        if is_scratch(tenant) {
            return Ok(());
        }
        let fresh = std::time::Duration::from_secs(self.cfg.usage.flush_secs.max(1));
        // What was read earlier decides only while it says there is room. A refusal is
        // decided on what the store holds now: a deletion or a raised quota frees a tenant
        // at once, and no write is refused on a count that has since gone down.
        if self.meter.admit(tenant, fresh, records, bytes) {
            return Ok(());
        }
        // Read again when a limit is changed or the tenant erased meanwhile.
        while !self.quota_read(tenant, principal, records, bytes).await? {}
        Ok(())
    }

    /// Decide a write on what the store holds now, and keep what was read for the next ones.
    /// False when that was overtaken by a change, and decided nothing.
    async fn quota_read(&self, tenant: &str, principal: &str, records: u64, bytes: u64) -> anyhow::Result<bool> {
        let drops = self.meter.quota_dropped.load(Ordering::Relaxed);
        // Taken before the read: what is read is at least as new as this says.
        let began = std::time::Instant::now();
        let read = async {
            let budget = self.store.budget_get(tenant).await?;
            let b = &self.cfg.budgets;
            let max_records = budget.as_ref().map(|x| x.records).unwrap_or_default().effective(b.max_records);
            let max_bytes = budget.as_ref().map(|x| x.bytes).unwrap_or_default().effective(b.max_bytes);
            let (records, bytes) = if max_records.is_some() || max_bytes.is_some() { self.store.tenant_storage(tenant).await? } else { (0, 0) };
            let budget_at = budget.as_ref().map(|x| x.updated_at.timestamp_micros()).unwrap_or(0);
            anyhow::Ok(QuotaSeen { at: began, max_records, max_bytes, records: records.max(0) as u64, bytes: bytes.max(0) as u64, budget_at })
        };
        let q = read.await.map_err(|e| crate::error::unavailable(format!("the tenant's storage quota could not be read ({e:#}): the write is refused; retry")))?;
        if let Some((what, used, max)) = q.over() {
            crate::metrics::inc("memhouse_quota_refusals_total", &[], 1.0);
            let (start, end) = self.cfg.budgets.period.bounds(Utc::now());
            let key: QuotaMarkKey = (tenant.to_string(), start.timestamp(), q.budget_at);
            if self.meter.first_refusal(&key) {
                let audit = AuditEntry {
                    actor: principal.to_string(),
                    action: Mark::Quota.action().into(),
                    subject: None,
                    memory_id: None,
                    detail: json!({ "period_start": start, "records": q.records, "bytes": q.bytes, "max_records": q.max_records, "max_bytes": q.max_bytes }),
                };
                if let Err(err) = self.store.budget_mark(tenant, start, end, Mark::Quota, &audit).await {
                    // The refusal stands; the mark is tried again by the next refused write.
                    self.meter.marked.lock().expect("marked").remove(&key);
                    tracing::warn!("budget: the quota refusal was not audited: {err:#}");
                }
            }
            return Err(quota_refused(what, used, max));
        }
        Ok(self.meter.keep_quota(tenant, drops, q, records, bytes))
    }

    /// The tenant's budget and quota state now.
    pub async fn budget_state(&self, tenant: &str) -> anyhow::Result<BudgetState> {
        let b = &self.cfg.budgets;
        let now = Utc::now();
        let (start, end) = b.period.bounds(now);
        let budget = self.store.budget_get(tenant).await?;
        let period = self.store.budget_period(tenant, start).await?.unwrap_or_else(|| BudgetPeriod::empty(tenant, start, end));
        let reserved = period.reserved_micro_usd;
        let limit = budget.as_ref().map(|x| x.spend).unwrap_or_default();
        let cap = limit.effective(micro_usd(b.spend_usd) as u64).map(|c| i64::try_from(c).unwrap_or(i64::MAX));
        let used = period.spent_micro_usd.saturating_add(reserved);
        let soft = b.soft_pct.min(100);
        let lower = b.lower_tier_pct.clamp(soft, 100);
        let stage = cap.map(|c| Stage::of(used, c, soft, lower)).unwrap_or(Stage::Normal);
        let (records, bytes) = self.store.tenant_storage(tenant).await?;
        let max_records = budget.as_ref().map(|x| x.records).unwrap_or_default().effective(b.max_records);
        let max_bytes = budget.as_ref().map(|x| x.bytes).unwrap_or_default().effective(b.max_bytes);
        let exceeded = over_quota(max_records, max_bytes, records, bytes);
        let since = |at: Stage, mark: Option<DateTime<Utc>>| (stage >= at).then(|| mark.unwrap_or(now));
        Ok(BudgetState {
            period_start: start,
            period_end: end,
            spend: SpendState {
                limit_usd: cap.map(usd),
                limit_source: match (limit, cap) {
                    (Limit::Capped(_), _) => "tenant",
                    (Limit::Default, Some(_)) => "default",
                    _ => "unlimited",
                }
                .into(),
                spent_usd: usd(period.spent_micro_usd),
                reserved_usd: usd(reserved),
                expired_usd: usd(period.expired_micro_usd),
                used_pct: cap.filter(|c| *c > 0).map(|c| (used as f64 * 100.0 / c as f64 * 100.0).round() / 100.0),
                soft_pct: soft,
                lower_tier_pct: lower,
                calls: period.calls.max(0) as u64,
                unpriced_calls: period.unpriced_calls.max(0) as u64,
                failed_calls: period.failed_calls.max(0) as u64,
                refused_calls: period.refused_calls.max(0) as u64,
            },
            stage,
            deferring_since: since(Stage::Soft, period.deferred_at.or(period.soft_at)),
            lowered_since: since(Stage::Lowered, period.lowered_at),
            capped_since: since(Stage::Capped, period.capped_at),
            deferred_jobs: self.store.enrich_status(tenant, None).await?.deferred,
            quota: QuotaState { max_records, max_bytes, records, bytes, exceeded, refused_since: period.quota_at.filter(|_| exceeded) },
        })
    }

    /// The usage report of a tenant (`GET /v1/usage`, `memhouse usage`).
    pub async fn usage_report(&self, tenant: &str, q: &UsageQuery) -> anyhow::Result<UsageReport> {
        let now = Utc::now();
        let from = q.from.unwrap_or_else(|| self.cfg.budgets.period.bounds(now).0);
        let to = q.to.unwrap_or(now);
        if to <= from {
            return Err(crate::error::invalid("`to` must be after `from`"));
        }
        let from = bucket_of(from);
        let by_agent = match q.group_by.as_deref() {
            None => false,
            Some("agent") => true,
            Some(other) => return Err(crate::error::invalid(format!("group_by is \"agent\", not {other:?}"))),
        };
        let rows = self.store.usage_sums(tenant, from, to).await?;
        let agents = by_agent.then(|| {
            let mut per: BTreeMap<&str, Vec<UsageDelta>> = BTreeMap::new();
            for r in &rows {
                per.entry(r.principal.as_str()).or_default().push(r.clone());
            }
            per.into_iter().map(|(p, rows)| AgentUsage { principal: p.to_string(), totals: totals(&rows, &self.cfg.usage) }).collect()
        });
        let storage = if to >= now {
            let (records, bytes) = self.store.tenant_storage(tenant).await?;
            Some(StorageUsage { records, bytes, sampled_at: now, source: "live".into() })
        } else {
            self.store.usage_storage(tenant, from, to).await?.into_iter().max_by_key(|s| s.sampled_at).map(|s| StorageUsage {
                records: s.records,
                bytes: s.bytes,
                sampled_at: s.sampled_at,
                source: "sample".into(),
            })
        };
        let mut notes = vec![
            "tokens_avoided and turns_avoided are estimates from counts, not measurements (the comparison with a no-memory holdout is not part of this report)".to_string(),
            "counts are kept per hour and per process until its next flush; a process that dies loses what it counted since its last flush".to_string(),
            "the budget's spend is counted durably at each model call and does not depend on the flush".to_string(),
        ];
        let t = totals(&rows, &self.cfg.usage);
        if t.unpriced_calls > 0 {
            notes.push(format!("{} model call(s) reported no cost: model_cost_usd leaves them out, and the budget charged each at its reservation", t.unpriced_calls));
        }
        if self.meter.dropped() > 0 {
            notes.push(format!("this process dropped {} count(s) while the store refused its flushes", self.meter.dropped()));
        }
        Ok(UsageReport {
            tenant: tenant.to_string(),
            totals: t,
            by_agent: agents,
            storage,
            budget: self.budget_state(tenant).await?,
            coverage: UsageCoverage { from, to: covered_to(to, now), metered_since: self.store.usage_since(tenant).await?, flush_secs: self.cfg.usage.flush_secs, notes },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    #[test]
    fn periods_are_calendar_spans_in_utc() {
        let b = |k: PeriodKind, t: &str| k.bounds(at(t));
        assert_eq!(b(PeriodKind::Month, "2026-12-14T10:30:00Z"), (at("2026-12-01T00:00:00Z"), at("2027-01-01T00:00:00Z")));
        // The last instant of a month and the first of the next are in different periods.
        assert_eq!(b(PeriodKind::Month, "2026-12-31T23:59:59.999999Z").0, at("2026-12-01T00:00:00Z"));
        assert_eq!(b(PeriodKind::Month, "2027-01-01T00:00:00Z"), (at("2027-01-01T00:00:00Z"), at("2027-02-01T00:00:00Z")));
        // February of a leap year.
        assert_eq!(b(PeriodKind::Month, "2028-02-29T12:00:00Z"), (at("2028-02-01T00:00:00Z"), at("2028-03-01T00:00:00Z")));
        // A time given with an offset is read in UTC: 1 January 01:00 +03:00 is still December.
        assert_eq!(b(PeriodKind::Month, "2027-01-01T01:00:00+03:00").0, at("2026-12-01T00:00:00Z"));
        // 14 December 2026 is a Monday.
        assert_eq!(b(PeriodKind::Week, "2026-12-16T08:00:00Z"), (at("2026-12-14T00:00:00Z"), at("2026-12-21T00:00:00Z")));
        assert_eq!(b(PeriodKind::Week, "2026-12-20T23:59:59Z").0, at("2026-12-14T00:00:00Z"));
        assert_eq!(b(PeriodKind::Day, "2026-12-14T23:59:59Z"), (at("2026-12-14T00:00:00Z"), at("2026-12-15T00:00:00Z")));
    }

    #[test]
    fn writes_at_the_same_time_are_each_counted_against_the_quota() {
        let meter = Meter::default();
        let seen = QuotaSeen { at: std::time::Instant::now(), max_records: Some(500), max_bytes: None, records: 100, bytes: 0, budget_at: 0 };
        meter.quota.lock().unwrap().insert("acme".into(), seen);
        let fresh = std::time::Duration::from_secs(3600);
        let admitted: usize = std::thread::scope(|s| {
            let writers: Vec<_> = (0..8).map(|_| s.spawn(|| (0..100).filter(|_| meter.admit("acme", fresh, 1, 10)).count())).collect();
            writers.into_iter().map(|w| w.join().unwrap()).sum()
        });
        assert_eq!(admitted, 400);
        assert!(!meter.admit("another", fresh, 1, 10), "a tenant that was not read was admitted");
    }

    #[test]
    fn buckets_are_whole_hours() {
        assert_eq!(bucket_of(at("2026-12-14T10:59:59.9Z")), at("2026-12-14T10:00:00Z"));
        assert_eq!(bucket_of(at("2026-12-14T11:00:00Z")), at("2026-12-14T11:00:00Z"));
        assert_eq!(bucket_of(at("1969-12-31T23:30:00Z")), at("1969-12-31T23:00:00Z"));
    }

    #[test]
    fn a_cost_is_never_rounded_down_to_nothing() {
        assert_eq!(micro_usd(0.001), 1000);
        assert_eq!(micro_usd(0.0000001), 1);
        assert_eq!(micro_usd(1.5), 1_500_000);
        assert_eq!((micro_usd(0.0), micro_usd(-1.0), micro_usd(f64::NAN)), (0, 0, 0));
        assert_eq!(usd(1_250_000), 1.25);
    }

    #[test]
    fn a_reservation_is_the_largest_cost_of_the_call() {
        let p = Pricing { input_usd_per_mtok: 1.0, output_usd_per_mtok: 2.0, max_output_tokens: 100, added_input_bytes: 0 };
        // 10 + 20 bytes of prompt and 64 of framing at $1 per million, 100 tokens at $2.
        assert_eq!(reservation_for(Some(p), &"s".repeat(10), &"u".repeat(20), 0.01), 94 + 200);
        // No price: the configured amount, and never nothing.
        assert_eq!(reservation_for(None, "s", "u", 0.01), 10_000);
        assert_eq!(reservation_for(None, "s", "u", 0.0), 1);
    }

    /// The last hour of a window is counted whole, and the report says so; never past now.
    #[test]
    fn the_coverage_ends_where_the_counts_do() {
        let now = at("2026-12-14T12:20:00Z");
        for (to, covered) in [
            ("2026-12-14T10:30:00Z", "2026-12-14T11:00:00Z"),
            ("2026-12-14T10:00:00Z", "2026-12-14T10:00:00Z"),
            ("2026-12-14T12:10:00Z", "2026-12-14T12:20:00Z"),
            ("2026-12-14T12:20:00Z", "2026-12-14T12:20:00Z"),
            ("2026-12-15T09:10:00Z", "2026-12-15T09:10:00Z"),
        ] {
            assert_eq!(covered_to(at(to), now), at(covered), "{to}");
        }
    }

    /// A read of the quota that a change overtook is not kept: the old limits do not come back.
    #[test]
    fn a_quota_read_before_a_change_is_not_kept() {
        let m = Meter::default();
        let read = || QuotaSeen { at: std::time::Instant::now(), max_records: Some(100), max_bytes: None, records: 50, bytes: 0, budget_at: 0 };
        let drops = m.quota_dropped.load(Ordering::Relaxed);
        let old = read();
        m.drop_quota("t");
        assert!(!m.keep_quota("t", drops, old, 1, 0));
        assert!(m.quota.lock().unwrap().is_empty());
        assert!(m.keep_quota("t", drops + 1, read(), 1, 0));
        assert_eq!(m.quota.lock().unwrap()["t"].records, 51);
    }

    fn req(amount: i64, class: WorkClass) -> ReserveRequest {
        ReserveRequest {
            id: Uuid::new_v4(),
            tenant: "t".into(),
            period_start: at("2026-12-01T00:00:00Z"),
            period_end: at("2027-01-01T00:00:00Z"),
            amount_micro_usd: amount,
            purpose: "enrichment".into(),
            class,
            now: at("2026-12-14T00:00:00Z"),
            began: at("2026-12-14T00:00:00Z"),
            expires_at: at("2026-12-14T00:15:00Z"),
            default_cap_micro_usd: 1000,
            soft_pct: 80,
            lower_tier_pct: 90,
            hold: true,
        }
    }

    fn period(spent: i64) -> BudgetPeriod {
        BudgetPeriod { spent_micro_usd: spent, ..BudgetPeriod::empty("t", at("2026-12-01T00:00:00Z"), at("2027-01-01T00:00:00Z")) }
    }

    fn marks(d: &Decision) -> Vec<Mark> {
        d.marks.iter().map(|(m, _)| *m).collect()
    }

    #[test]
    fn work_stops_in_order_as_spend_nears_the_cap() {
        // Below the soft threshold everything runs.
        for class in [WorkClass::Deferrable, WorkClass::LargeTier, WorkClass::Required] {
            let d = decide(&req(100, class), None, &period(600), 0);
            assert!(d.granted && d.marks.is_empty(), "{class:?} {d:?}");
        }
        // At 80%: deferrable work waits; the large tier and the rest still run.
        let d = decide(&req(10, WorkClass::Deferrable), None, &period(800), 0);
        assert_eq!((d.granted, d.refusal, marks(&d)), (false, Some(RefusalKind::Deferred), vec![Mark::Deferred, Mark::Soft]));
        assert!(decide(&req(10, WorkClass::LargeTier), None, &period(800), 0).granted);
        // A call that would cross the soft threshold is not deferrable work's to make.
        assert!(!decide(&req(300, WorkClass::Deferrable), None, &period(600), 0).granted);
        // At 90%: the large model is not used; the small one is.
        let d = decide(&req(10, WorkClass::LargeTier), None, &period(900), 0);
        assert_eq!((d.granted, d.refusal), (false, Some(RefusalKind::TierLowered)));
        assert!(marks(&d).contains(&Mark::Lowered));
        assert!(decide(&req(100, WorkClass::Required), None, &period(900), 0).granted);
        // At the cap: nothing. A call that fits exactly is the last one.
        assert!(decide(&req(100, WorkClass::Required), None, &period(900), 0).granted);
        let d = decide(&req(101, WorkClass::Required), None, &period(900), 0);
        assert_eq!((d.granted, d.refusal, marks(&d)), (false, Some(RefusalKind::Cap), vec![Mark::Capped, Mark::Soft]));
        // Open reservations count as spent: two workers cannot both take the last room.
        assert!(!decide(&req(60, WorkClass::Required), None, &period(900), 50).granted);
        assert!(decide(&req(50, WorkClass::Required), None, &period(900), 50).granted);
    }

    #[test]
    fn a_mark_is_set_once_and_the_soft_threshold_on_the_call_that_reaches_it() {
        let d = decide(&req(200, WorkClass::Required), None, &period(600), 0);
        assert_eq!((d.granted, marks(&d)), (true, vec![Mark::Soft]));
        assert_eq!(d.marks[0].1.action, "budget.soft_threshold");
        let mut marked = period(800);
        marked.soft_at = Some(at("2026-12-10T00:00:00Z"));
        assert!(decide(&req(10, WorkClass::Required), None, &marked, 0).marks.is_empty());
        marked.capped_at = marked.soft_at;
        assert!(decide(&req(900, WorkClass::Required), None, &marked, 0).marks.is_empty());
    }

    #[test]
    fn a_tenants_own_limit_replaces_the_default_and_no_limit_is_explicit() {
        let budget = |spend: Limit| TenantBudget {
            tenant: "t".into(),
            spend,
            records: Limit::Default,
            bytes: Limit::Default,
            updated_at: at("2026-12-01T00:00:00Z"),
            updated_by: "op".into(),
            reason: "r".into(),
        };
        let over = period(5000);
        assert!(!decide(&req(1, WorkClass::Required), None, &over, 0).granted);
        assert!(decide(&req(1, WorkClass::Required), Some(&budget(Limit::Capped(10_000))), &over, 0).granted);
        let d = decide(&req(1, WorkClass::Required), Some(&budget(Limit::Unlimited)), &over, 0);
        assert_eq!((d.granted, d.cap_micro_usd), (true, None));
        // A cap of nothing allows nothing.
        assert!(!decide(&req(1, WorkClass::Required), Some(&budget(Limit::Capped(0))), &period(0), 0).granted);
        // No default and no row: no limit.
        let mut r = req(1, WorkClass::Required);
        r.default_cap_micro_usd = 0;
        assert_eq!(decide(&r, None, &over, 0).cap_micro_usd, None);
        // A stored limit that cannot be read is an error, never "no limit".
        assert!(Limit::stored("capped", None).is_err() && Limit::stored("open", Some(1)).is_err() && Limit::stored("capped", Some(-1)).is_err());
        assert_eq!(Limit::stored("capped", Some(7)).unwrap(), Limit::Capped(7));
    }

    #[test]
    fn a_budget_change_keeps_the_limits_it_does_not_name_and_says_before_and_after() {
        let change = BudgetChange { tenant: "t".into(), spend: Some(Limit::Capped(5)), by: "op".into(), reason: "trial".into(), ..Default::default() };
        let (first, audit) = change.apply(None);
        assert_eq!((first.spend, first.records, first.bytes), (Limit::Capped(5), Limit::Default, Limit::Default));
        assert_eq!((audit.action.as_str(), audit.actor.as_str(), &audit.detail["reason"], &audit.detail["before"]), ("budget.set", "op", &json!("trial"), &json!(null)));
        let raise = BudgetChange { tenant: "t".into(), records: Some(Limit::Capped(100)), by: "op2".into(), reason: "more".into(), ..Default::default() };
        let (second, audit) = raise.apply(Some(&first));
        assert_eq!((second.spend, second.records), (Limit::Capped(5), Limit::Capped(100)));
        assert_eq!(audit.detail["before"]["spend_micro_usd"], json!({ "mode": "capped", "cap": 5 }));
        assert_eq!(audit.detail["after"]["records"], json!({ "mode": "capped", "cap": 100 }));
    }

    fn fact(tokens: u64, source: u64, session: &str) -> Returned<'_> {
        Returned { tokens, source_tokens: Some(source), session: Some(session), committed: true, created_at: at("2026-12-01T00:00:00Z") }
    }

    #[test]
    fn tokens_avoided_is_source_less_injected_floored_and_capped() {
        let now = at("2026-12-14T00:00:00Z");
        let own = Returned { tokens: 50, source_tokens: None, session: Some("s9"), committed: true, created_at: now };
        // Two facts of one session (the larger source counts once), one of another, a round.
        let n = recall_numbers(&[fact(20, 400, "s1"), fact(10, 300, "s1"), fact(15, 200, "s2"), own], Some("s9"), now, 4000, 1800);
        assert_eq!((n.tokens_injected, n.source_tokens, n.tokens_avoided, n.capped), (95, 400 + 200 + 50, 555, false));
        // Memories that stand for themselves avoid nothing.
        let n = recall_numbers(&[own, own], Some("s9"), now, 4000, 1800);
        assert_eq!((n.tokens_injected, n.source_tokens, n.tokens_avoided), (100, 100, 0));
        // A fact longer than its rounds: floored, never negative.
        assert_eq!(recall_numbers(&[fact(80, 30, "s1")], None, now, 4000, 1800).tokens_avoided, 0);
        // The cap.
        let n = recall_numbers(&[fact(10, 90_000, "s1")], None, now, 4000, 1800);
        assert_eq!((n.tokens_avoided, n.capped), (4000, true));
        assert_eq!(recall_numbers(&[], None, now, 4000, 1800), RecallNumbers::default());
    }

    #[test]
    fn a_turn_is_avoided_by_a_committed_memory_from_outside_the_session() {
        let now = at("2026-12-14T00:00:00Z");
        let m = |session: Option<&'static str>, committed: bool, age_secs: i64| Returned {
            tokens: 10,
            source_tokens: None,
            session,
            committed,
            created_at: now - Duration::seconds(age_secs),
        };
        let turn = |r: &[Returned<'_>], s: Option<&str>| recall_numbers(r, s, now, 4000, 1800).turn_avoided;
        // The recall names its session: a memory of another session, or of none, counts.
        assert!(turn(&[m(Some("s1"), true, 5)], Some("s2")));
        assert!(turn(&[m(None, true, 5)], Some("s2")));
        assert!(!turn(&[m(Some("s2"), true, 99_999)], Some("s2")));
        // A candidate is not something the user would have been told.
        assert!(!turn(&[m(Some("s1"), false, 99_999)], Some("s2")));
        // No session named: only a memory old enough not to be of this conversation.
        assert!(!turn(&[m(Some("s1"), true, 60)], None));
        assert!(turn(&[m(Some("s1"), true, 1800)], None));
        assert!(!turn(&[], None));
    }

    #[test]
    fn the_meter_adds_up_and_is_bounded() {
        let m = Meter::default();
        for _ in 0..3 {
            m.add(2, std::time::Instant::now(), ("t", "agent:a"), metric::OP, ("remember", "ok"), 1);
        }
        m.add(2, std::time::Instant::now(), ("t", "agent:a"), metric::OP, ("recall", "ok"), 1);
        // The map is full: a new counter is dropped and counted, an old one still adds.
        m.add(2, std::time::Instant::now(), ("t", "agent:b"), metric::OP, ("recall", "ok"), 1);
        m.add(2, std::time::Instant::now(), ("t", "agent:a"), metric::OP, ("recall", "ok"), 4);
        m.add(2, std::time::Instant::now(), ("t", "agent:a"), metric::OP, ("forget", "ok"), 0);
        assert_eq!((m.pending(), m.dropped()), (2, 1));
        let rows = m.take();
        assert_eq!(rows.iter().map(|r| (r.name.as_str(), r.value)).collect::<Vec<_>>(), vec![("recall", 5), ("remember", 3)]);
        assert_eq!(m.pending(), 0);
        // A failed flush puts its rows back, and they add to what was counted meanwhile.
        m.add(9, std::time::Instant::now(), ("t", "agent:a"), metric::OP, ("recall", "ok"), 1);
        m.put_back(&rows);
        let again = m.take();
        assert_eq!(again.iter().map(|r| (r.name.as_str(), r.value)).collect::<Vec<_>>(), vec![("recall", 6), ("remember", 3)]);
        // An erased tenant's counts are not written afterwards.
        m.add(9, std::time::Instant::now(), ("t", "a"), metric::OP, ("recall", "ok"), 1);
        m.add(9, std::time::Instant::now(), ("u", "a"), metric::OP, ("recall", "ok"), 1);
        m.forget_tenant("t");
        assert_eq!(m.take().iter().map(|r| r.tenant.as_str()).collect::<Vec<_>>(), vec!["u"]);
    }

    #[test]
    fn counters_of_a_flush_under_way_count_against_the_bound_and_a_cancelled_one_keeps_them() {
        let m = Meter::default();
        let count = |name: &'static str| m.add(3, std::time::Instant::now(), ("t", "a"), metric::OP, (name, "ok"), 1);
        count("recall");
        count("remember");
        let batch = Batch { meter: &m, rows: m.take(), writing: false, ended: false };
        assert!(m.pending() == 0 && m.unwritten());
        // Two are in flight: there is room for one more, not for two.
        count("forget");
        count("revise");
        assert_eq!((m.pending(), m.dropped()), (1, 1));
        // Cancelled before it wrote: its counters are back, and the bound holds.
        drop(batch);
        assert_eq!((m.pending(), m.dropped()), (3, 1));
        // Cancelled while it wrote: whether they are stored is not known, and it is said.
        drop(Batch { meter: &m, rows: m.take(), writing: true, ended: false });
        assert_eq!((m.pending(), m.dropped(), m.unwritten()), (0, 4, false));
    }

    #[test]
    fn totals_sum_rows_and_keep_unpriced_calls_apart() {
        let row = |principal: &str, metric: &str, name: &str, detail: &str, value: i64| UsageDelta {
            tenant: "t".into(),
            principal: principal.into(),
            bucket: at("2026-12-14T10:00:00Z"),
            metric: metric.into(),
            name: name.into(),
            detail: detail.into(),
            value,
        };
        let rows = vec![
            row("a", metric::OP, "remember", "ok", 3),
            row("b", metric::OP, "remember", "ok", 2),
            row("a", metric::OP, "remember", "quota_exceeded", 1),
            row("enrich", metric::MODEL_CALLS, "enrichment", "small", 4),
            row("enrich", metric::MODEL_INPUT_TOKENS, "enrichment", "small", 400),
            row("enrich", metric::MODEL_OUTPUT_TOKENS, "enrichment", "small", 80),
            row("enrich", metric::MODEL_COST, "enrichment", "small", 3000),
            row("enrich", metric::MODEL_UNPRICED, "enrichment", "small", 1),
            row("enrich", metric::MODEL_REFUSED, "enrichment", "large", 2),
            row("a", metric::RECALLS, "", "", 5),
            row("a", metric::TOKENS_INJECTED, "", "", 500),
            row("a", metric::SOURCE_TOKENS, "", "", 2000),
            row("a", metric::TOKENS_AVOIDED, "", "", 1500),
            row("a", metric::TURNS_AVOIDED, "", "", 4),
        ];
        let t = totals(&rows, &crate::config::UsageConfig::default());
        assert_eq!(
            t.operations,
            vec![OpCount { op: "remember".into(), outcome: "ok".into(), count: 5 }, OpCount { op: "remember".into(), outcome: "quota_exceeded".into(), count: 1 }]
        );
        let small = t.model.iter().find(|m| m.tier == "small").unwrap();
        assert_eq!((small.calls, small.input_tokens, small.output_tokens, small.cost_usd, small.unpriced_calls), (4, 400, 80, 0.003, 1));
        assert_eq!(t.model.iter().find(|m| m.tier == "large").unwrap().refused_calls, 2);
        assert_eq!((t.model_cost_usd, t.unpriced_calls, t.recalls, t.tokens_injected), (0.003, 1, 5, 500));
        assert!(t.estimates.estimate);
        assert_eq!((t.estimates.tokens_avoided, t.estimates.turns_avoided, t.estimates.inputs.source_tokens, t.estimates.inputs.recalls), (1500, 4, 2000, 5));
    }

    /// A shutdown may give up on a worker while the store is asked to settle its call: the
    /// settlement is then kept, with the real cost, for the final flush.
    #[test]
    fn a_settlement_cancelled_on_its_way_is_kept_for_the_next_flush() {
        let m = Meter::default();
        let (id, how) = (Uuid::new_v4(), Settlement::Spent { micro_usd: 800, priced: true });
        drop(Unsettled { meter: &m, id, how, ended: true });
        assert!(!m.unwritten());
        drop(Unsettled { meter: &m, id, how, ended: false });
        assert!(m.unwritten());
        assert_eq!(m.unsettled.lock().unwrap().get(&id), Some(&how));
    }

    /// What a call in progress has reserved is not spent: work it keeps out is tried again soon,
    /// and work that the spend itself keeps out waits for the next period.
    #[test]
    fn work_that_only_reservations_keep_out_does_not_wait_for_the_next_period() {
        let req = |class, amount| {
            let now = Utc::now();
            ReserveRequest {
                id: Uuid::new_v4(),
                tenant: "t".into(),
                period_start: now,
                period_end: now + Duration::days(9),
                amount_micro_usd: amount,
                purpose: "enrichment".into(),
                class,
                now,
                began: now,
                expires_at: now,
                default_cap_micro_usd: 1000,
                soft_pct: 80,
                lower_tier_pct: 90,
                hold: true,
            }
        };
        let out = |spent, reserved| ReserveOutcome {
            granted: false,
            refusal: Some(RefusalKind::Cap),
            cap_micro_usd: Some(1000),
            spent_micro_usd: spent,
            reserved_micro_usd: reserved,
            marked: vec![],
            budget_at: None,
        };
        assert!(only_reserved(&req(WorkClass::Required, 100), &out(300, 650)));
        assert!(!only_reserved(&req(WorkClass::Required, 100), &out(950, 0)));
        // More than is left whatever the calls in progress cost.
        assert!(!only_reserved(&req(WorkClass::Required, 800), &out(300, 650)));
        assert!(only_reserved(&req(WorkClass::Deferrable, 100), &out(300, 500)));
        assert!(!only_reserved(&req(WorkClass::Deferrable, 0), &out(800, 0)));
        assert!(!only_reserved(&req(WorkClass::LargeTier, 0), &out(900, 0)));
    }

    /// The list of erasures is kept short, and work that outlives an entry is still not counted.
    #[test]
    fn a_forgotten_erasure_still_covers_the_work_from_before_it() {
        let m = Meter::default();
        let began = std::time::Instant::now();
        m.forget_tenant("t");
        m.erased.lock().unwrap().prune(std::time::Duration::ZERO);
        assert!(m.erased.lock().unwrap().at.is_empty());
        m.add(9, began, ("t", "a"), metric::MODEL_CALLS, ("enrichment", "small"), 1);
        assert_eq!(m.pending(), 0, "a call older than an erasure no longer listed was counted");
        m.add(9, std::time::Instant::now(), ("t", "a"), metric::RECALLS, ("", ""), 1);
        assert_eq!(m.pending(), 1);
    }

    /// Work that began before its tenant was erased leaves no count when it ends; the tenant's
    /// later work is counted, and other tenants' always.
    #[test]
    fn work_from_before_an_erasure_is_not_counted_after_it() {
        let m = Meter::default();
        let began = std::time::Instant::now();
        m.add(9, began, ("t", "a"), metric::RECALLS, ("", ""), 1);
        m.forget_tenant("t");
        m.add(9, began, ("t", "a"), metric::MODEL_CALLS, ("enrichment", "small"), 1);
        assert_eq!(m.pending(), 0, "a call that straddled the erasure was counted");
        m.add(9, began, ("u", "a"), metric::RECALLS, ("", ""), 1);
        m.add(9, std::time::Instant::now(), ("t", "a"), metric::RECALLS, ("", ""), 1);
        assert_eq!(m.pending(), 2);
    }

    /// A command that ends asks `unwritten` while the flush timer may be putting a failed batch
    /// back: at no moment of that do the counts look written.
    #[test]
    fn counts_put_back_by_a_failed_flush_are_never_seen_as_written() {
        let m = Meter::default();
        m.add(100, std::time::Instant::now(), ("t", "p"), metric::RECALLS, ("", ""), 1);
        let done = std::sync::atomic::AtomicBool::new(false);
        let seen_written = std::thread::scope(|s| {
            let flushes = s.spawn(|| {
                for _ in 0..200_000 {
                    let rows = m.take();
                    m.put_back(&rows);
                }
                done.store(true, Ordering::Relaxed);
            });
            let mut seen = 0;
            while !done.load(Ordering::Relaxed) && !flushes.is_finished() {
                seen += !m.unwritten() as u32;
            }
            seen
        });
        assert_eq!(seen_written, 0, "a count that no store has was reported as written");
        assert_eq!(m.pending(), 1);
    }

    #[test]
    fn a_scratch_tenants_spend_is_its_owners() {
        let scratch = format!("acme{}0123abcd", crate::eval::SCRATCH_MARK);
        assert_eq!((owner_of(&scratch), owner_of("acme")), ("acme", "acme"));
        assert!(is_scratch(&scratch) && !is_scratch("acme"));
    }

    #[test]
    fn stages_follow_the_thresholds() {
        let s = |used| Stage::of(used, 1000, 80, 90);
        assert_eq!(
            (s(0), s(799), s(800), s(899), s(900), s(999), s(1000), s(5000)),
            (Stage::Normal, Stage::Normal, Stage::Soft, Stage::Soft, Stage::Lowered, Stage::Lowered, Stage::Capped, Stage::Capped)
        );
        // A lower-tier threshold below the soft one is read as the soft one.
        assert_eq!(Stage::of(850, 1000, 80, 10), Stage::Lowered);
    }
}

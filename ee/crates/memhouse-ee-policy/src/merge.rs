// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! Merging policy layers (POL-06): what each layer sets, field by field, from the tenant's policy
//! down, and every conflict between two layers with the rule that decides it.
//!
//! - A governance field takes the strictest value ([`Class`]); a lower layer that would loosen what
//!   a layer above it set never wins (PR-1, the rule `compile` holds against governance).
//! - A tuning field takes the value of the most specific layer that sets it (agent, team, org).
//! - Retention is the org layer's alone ([`LayerSpec::compile`] refuses it in the others).
//!
//! The merged fields are then compiled as one spec, so the governance floor and every range check
//! hold for the result exactly as for a single policy.
//!
//! Where two layers declare one field differently, the merge records the pair: both declared
//! values, the rule between the two, and the layer whose value runs for the caller the layers were
//! merged for. For the layer being validated, proposed or approved, an attempt to loosen what runs
//! above it is `refused` (a violation); for a layer that is already active under a layer that
//! changes, it is `overridden` (reported, and the change needs the approver's word).

use crate::spec::LayerSpec;
use memhouse_core::policy::{compile, default_policy, diff, flatten, CompiledBody, CompiledPolicy, PolicyChange, PolicySpec, RetentionScope, TypeGate, Violation};
use memhouse_core::types::MemoryKind;
use memhouse_core::Config;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// A team or agent layer merged into a compiled policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayerRef {
    /// `team:<id>` or `agent:<id>`.
    pub layer: String,
    pub name: String,
    /// The spec's version number; absent for a draft that was only validated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    pub spec_hash: String,
}

/// Which rule decides a conflict between two layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictRule {
    /// A governance field: the stricter value wins, here the lower layer's.
    Strictest,
    /// A tuning field: the most specific layer wins (agent, then team, then org).
    MostSpecific,
    /// The lower layer would loosen the upper one: its spec does not compile.
    Refused,
    /// An active lower layer is looser than the upper one: the upper value wins and the lower
    /// layer's setting has no effect.
    Overridden,
}

impl ConflictRule {
    pub fn as_str(&self) -> &'static str {
        match self {
            ConflictRule::Strictest => "strictest",
            ConflictRule::MostSpecific => "most_specific",
            ConflictRule::Refused => "refused",
            ConflictRule::Overridden => "overridden",
        }
    }
}

/// One field that two layers set differently, and what decides it (POL-06).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PolicyConflict {
    /// The spec field, e.g. `write_gate.max_content_chars` or `redaction.actions.card`.
    pub path: String,
    /// The layer above (`org`, `team:<id>`) and what it sets. `combined` where the entry is
    /// not of one layer's declaration: `upper_value` is then the value that runs above the
    /// lower layer, which the layers above it combine into.
    pub upper: String,
    pub upper_value: Value,
    /// The layer below (`team:<id>`, `agent:<id>`) and what it sets.
    pub lower: String,
    pub lower_value: Value,
    pub rule: ConflictRule,
    /// The layer whose value decides.
    pub winner: String,
    /// What runs for a caller under both layers: the field's value in the compiled policy
    /// (a list as the compiler orders it), as the effective policy's `fields` show it.
    pub effective: Value,
    pub reason: String,
    /// Set where the lower layer's agent is not a member of the upper layer's team now: the
    /// entry applies if the agent is or becomes a member. Reported with the team's proposal
    /// and recorded with its approval, which does not need the approver's word for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub potential: bool,
}

impl std::fmt::Display for PolicyConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {} sets {}, {} sets {}; {} wins ({}), effective {}",
            self.path,
            self.upper,
            self.upper_value,
            self.lower,
            self.lower_value,
            self.winner,
            self.rule.as_str(),
            self.effective
        )
    }
}

/// `GET /v1/policy-layers/conflicts`: every conflict between the tenant's active layers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyConflictReport {
    pub tenant: String,
    /// In layer and path order.
    pub conflicts: Vec<PolicyConflict>,
    /// Layers that are active but not applied as written, and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// One setting of a merged policy and the layer it comes from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectiveField {
    /// A field of the compiled policy, e.g. `ranking.recency_weight`.
    pub path: String,
    pub value: Value,
    /// `config` (the configuration and its governance), `org`, `team:<id>` or `agent:<id>`.
    pub layer: String,
}

/// `GET /v1/policy-layers/effective`: the policy a caller runs under, and where each setting is from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyEffective {
    pub tenant: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub policy: CompiledPolicy,
    pub fields: Vec<EffectiveField>,
    /// The conflicts between the layers merged here.
    pub conflicts: Vec<PolicyConflict>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// A team or agent layer with an active version, as the tenant's status lists it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayerStatus {
    /// `team:<id>` or `agent:<id>`.
    pub layer: String,
    /// The active spec version.
    pub version: u32,
    pub name: String,
    /// Settings of the layer that a stricter layer above it overrides.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overridden: Vec<PolicyConflict>,
    /// Set when the layer is not applied as written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Conflicts as an audit event keeps them: which field, between which layers, and who wins.
/// The values stay in the specs.
pub(crate) fn audit_conflicts(c: &[PolicyConflict]) -> Value {
    Value::Array(
        c.iter()
            .map(|c| {
                let mut v = json!({ "path": c.path, "upper": c.upper, "lower": c.lower, "rule": c.rule.as_str(), "winner": c.winner });
                if c.potential {
                    v["potential"] = json!(true);
                }
                v
            })
            .collect(),
    )
}

/// How a field of a lower layer is compared with the same field of a layer above it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// A list the lower layer may only narrow (`memory_types.allowed`, `language.enabled`).
    Narrow,
    /// A list the lower layer may only extend (denied labels, redaction categories, untrusted
    /// sources); as against governance, it must repeat what the upper layer lists.
    Extend,
    /// `auto` < `review`.
    Admission,
    /// A limit the lower layer may only lower (`write_gate.max_content_chars`).
    Lower,
    /// A switch that may be turned on, not off.
    On,
    /// `mask` < `redact` < `reject`.
    Action,
    /// A type's gate, by strictness; a gate that holds inferred signals is not replaced by one
    /// that commits them.
    Gate,
    /// `reviewer` < `admin`.
    Approver,
    /// No order of strictness: the most specific layer wins.
    Tuning,
    /// Retention: the org layer's alone.
    OrgOnly,
}

fn class(path: &str) -> Class {
    match path {
        "memory_types.allowed" | "language.enabled" => Class::Narrow,
        "write_gate.untrusted_sources" | "redaction.categories" | "recall.denied_labels" => Class::Extend,
        "write_gate.admission" => Class::Admission,
        "write_gate.max_content_chars" => Class::Lower,
        "write_gate.quarantine_injection" | "recall.audit_reads" => Class::On,
        p if p.starts_with("redaction.actions.") => Class::Action,
        p if p.starts_with("retention.") => Class::OrgOnly,
        p if p.starts_with("types.") => match p.rsplit('.').next().unwrap_or_default() {
            "gate" => Class::Gate,
            "agent_private" => Class::On,
            "approver" => Class::Approver,
            "retention_days" | "ttl_secs" => Class::OrgOnly,
            _ => Class::Tuning,
        },
        _ => Class::Tuning,
    }
}

/// What the lower layer's value is to the upper layer's.
enum Cmp {
    Same,
    /// Stricter: it wins, with this value.
    Tighter(Value),
    /// Looser: the upper layer wins, with this value (the two combined where a list can be).
    Looser(Value),
    /// Neither: the most specific wins.
    Specific,
}

fn items(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for s in v.as_array().into_iter().flatten().filter_map(Value::as_str) {
        if !out.iter().any(|x| x == s) {
            out.push(s.to_string());
        }
    }
    out
}

fn compare(class: Class, upper: &Value, lower: &Value) -> Cmp {
    if upper == lower {
        return Cmp::Same;
    }
    let rank = |v: &Value, order: &[&str]| v.as_str().and_then(|s| order.iter().position(|o| *o == s));
    let by_rank = |order: &[&str]| match (rank(upper, order), rank(lower, order)) {
        (Some(u), Some(l)) if l > u => Cmp::Tighter(lower.clone()),
        (Some(u), Some(l)) if l == u => Cmp::Same,
        // An unknown value never wins over a known one.
        _ => Cmp::Looser(upper.clone()),
    };
    match class {
        Class::Narrow => {
            let (u, l) = (items(upper), items(lower));
            if l.iter().all(|x| u.contains(x)) {
                if l.len() == u.len() {
                    Cmp::Same
                } else {
                    Cmp::Tighter(lower.clone())
                }
            } else {
                // What both allow, in the upper layer's order; a lower layer that shares
                // nothing with the upper one changes nothing.
                let both: Vec<String> = u.iter().filter(|x| l.contains(x)).cloned().collect();
                Cmp::Looser(if both.is_empty() { upper.clone() } else { json!(both) })
            }
        }
        Class::Extend => {
            let (u, l) = (items(upper), items(lower));
            if u.iter().all(|x| l.contains(x)) {
                if l.len() == u.len() {
                    Cmp::Same
                } else {
                    Cmp::Tighter(lower.clone())
                }
            } else {
                let mut all = u.clone();
                all.extend(l.into_iter().filter(|x| !u.contains(x)));
                Cmp::Looser(json!(all))
            }
        }
        Class::Admission => by_rank(&["auto", "review"]),
        Class::Action => by_rank(&["mask", "redact", "reject"]),
        Class::Approver => by_rank(&["reviewer", "admin"]),
        Class::On => match (upper.as_bool(), lower.as_bool()) {
            (Some(false), Some(true)) => Cmp::Tighter(lower.clone()),
            _ => Cmp::Looser(upper.clone()),
        },
        Class::Lower => match (upper.as_u64(), lower.as_u64()) {
            (Some(u), Some(l)) if l < u => Cmp::Tighter(lower.clone()),
            _ => Cmp::Looser(upper.clone()),
        },
        Class::Gate => {
            let gate = |v: &Value| serde_json::from_value::<TypeGate>(v.clone()).ok();
            match (gate(upper), gate(lower)) {
                (Some(u), Some(l)) if l.strictness() >= u.strictness() && (l.holds_signals() || !u.holds_signals()) => Cmp::Tighter(lower.clone()),
                _ => Cmp::Looser(upper.clone()),
            }
        }
        Class::Tuning | Class::OrgOnly => Cmp::Specific,
    }
}

/// Whether a setting of a compiled policy would be looser at `to` than it is at `from`, by the
/// order the merge uses for that field (POL-02: a drafted policy says which of its changes
/// loosen what runs now; whether they may is the compiler's decision, not this one's). Tuning
/// settings have no order. Retention is looser when records are kept longer.
fn looser(path: &str, from: &Value, to: &Value) -> bool {
    if from == to {
        return false;
    }
    match class(path) {
        Class::Tuning => false,
        Class::OrgOnly => match (from.as_u64(), to.as_u64()) {
            // Days; a lifetime in seconds is not a governance setting.
            (Some(f), Some(t)) if path.ends_with("_days") => kept_longer(f, t),
            _ => false,
        },
        // A category without an action of its own is redacted.
        Class::Action => {
            let plain = json!("redact");
            let side = |v: &Value| if v.is_null() { plain.clone() } else { v.clone() };
            matches!(compare(Class::Action, &side(from), &side(to)), Cmp::Looser(_))
        }
        _ if from.is_null() => false,
        c => matches!(compare(c, from, to), Cmp::Looser(_)),
    }
}

/// Whether a change of a compiled policy, from `before` to `after`, loosens a setting:
/// [`looser`], for the settings whose order needs more than the value. `languages`: the ones the
/// server reads, which a policy that names none runs with.
pub(crate) fn loosens(c: &PolicyChange, before: &CompiledBody, after: &CompiledBody, languages: &[String]) -> bool {
    if let Some(category) = c.path.strip_prefix("redaction.actions.") {
        // Nothing was done with a category that was off, so any action is stricter.
        return before.redaction.categories.iter().any(|x| x == category) && looser(&c.path, &c.from, &c.to);
    }
    if c.path == "retention.scopes" {
        return scopes_keep_longer(before, after);
    }
    if c.path == "languages" {
        let side = |v: &Value| if v.is_null() { json!(languages) } else { v.clone() };
        return looser("language.enabled", &side(&c.from), &side(&c.to));
    }
    looser(&c.path, &c.from, &c.to)
}

/// Whether some record can be kept longer under the retention rules of `after` than under those of
/// `before` (GOV-06). A record is kept by the rule of the most specific level that matches it, or
/// as long as its type is. So for every two rules, or type, that could be the ones that keep one
/// record before and after: is there such a record, and is it kept longer?
fn scopes_keep_longer(before: &CompiledBody, after: &CompiledBody) -> bool {
    type Rule<'a> = Option<&'a RetentionScope>;
    let of = |p: &'_ CompiledBody, kind: MemoryKind| p.retention.scopes.iter().filter(|r| r.kind == kind).cloned().collect::<Vec<_>>();
    // `rule` keeps the record in `rules`, which `other` matches too: no more specific rule of
    // `rules` has the value the record has at the level of `other`. At every other level the
    // record can have a value that no rule names.
    let keeps = |rule: Rule<'_>, rules: &[RetentionScope], other: Rule<'_>| {
        let hidden = |o: &RetentionScope| rule.is_none_or(|r| o.level < r.level) && rules.iter().any(|x| (x.level, &x.value) == (o.level, &o.value));
        !other.is_some_and(hidden)
    };
    MemoryKind::ALL.into_iter().any(|kind| {
        let (old, new) = (of(before, kind), of(after, kind));
        if old == new {
            return false;
        }
        let sides = |rules: &'_ [RetentionScope]| rules.iter().cloned().map(Some).chain([None]).collect::<Vec<_>>();
        let days = |r: Rule<'_>, p: &CompiledBody| r.map_or(p.types.of(kind).retention_days, |r| r.days);
        sides(&old).iter().any(|a| {
            sides(&new).iter().any(|b| {
                let (a, b) = (a.as_ref(), b.as_ref());
                // One record has one value at a level. What no rule keeps on either side is a change
                // of the type's own retention, which is a field of its own.
                let together = match (a, b) {
                    (Some(a), Some(b)) => a.level != b.level || a.value == b.value,
                    (None, None) => false,
                    _ => true,
                };
                together && keeps(a, &old, b) && keeps(b, &new, a) && kept_longer(days(a, before), days(b, after))
            })
        })
    })
}

/// Whether records are kept longer with `to` days than with `from`; 0 keeps them for ever.
fn kept_longer(from: impl Into<u64>, to: impl Into<u64>) -> bool {
    let (from, to) = (from.into(), to.into());
    from > 0 && (to == 0 || to > from)
}

/// Whether the layer being merged is the one under review (a loosening is refused) or one
/// that is already active (a loosening is overridden).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Candidate,
    Active,
}

/// A value as JSON text reads it back: a weight written `0.3` is `0.3`, not the nearest
/// 32-bit float spelled out, so a report shows what the author wrote.
pub(crate) fn plain<T: Serialize>(v: &T) -> Value {
    serde_json::to_string(v).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// The fields a spec sets, by dotted path. Lists are one field; `redaction.actions` is one
/// field per category.
pub(crate) fn spec_fields(spec: &LayerSpec) -> BTreeMap<String, Value> {
    let mut v = plain(&spec.spec);
    if let Some(o) = v.as_object_mut() {
        for k in ["format", "name", "description", "scope"] {
            o.remove(k);
        }
    }
    let mut out = BTreeMap::new();
    flatten("", &v, &mut out);
    out.retain(|k, v| !k.is_empty() && !v.is_null() && !v.as_object().is_some_and(|o| o.is_empty()));
    out
}

/// The value a governance field has in a compiled policy where no layer merged so far set
/// that field itself: what the configuration, a type's default or another setting supplies. A
/// category listed in `redaction.categories` without an action is redacted, so its implied
/// action is `redact`; a category that is off has none (any action is stricter). Lists are
/// not here: the merged spec is compiled under governance, which keeps every item the
/// configuration lists, and a list a layer set is in the stack.
fn implied(body: &CompiledBody, path: &str) -> Option<Value> {
    Some(match path {
        "write_gate.admission" => plain(&body.write_gate.admission),
        "write_gate.max_content_chars" => json!(body.write_gate.max_content_chars),
        "write_gate.quarantine_injection" => json!(body.write_gate.quarantine_injection),
        "recall.audit_reads" => json!(body.recall.audit_reads),
        p => {
            if let Some(c) = p.strip_prefix("redaction.actions.") {
                let on = body.redaction.categories.iter().any(|x| x == c);
                return on.then(|| plain(&body.redaction.actions.get(c).copied().unwrap_or(memhouse_core::config::RedactAction::Redact)));
            }
            let mut parts = p.split('.');
            let kind = parts.next().filter(|t| *t == "types").and_then(|_| parts.next()).and_then(|k| MemoryKind::ALL.into_iter().find(|x| x.as_str() == k))?;
            let t = body.types.of(kind);
            match parts.collect::<Vec<_>>().as_slice() {
                ["gate"] => plain(&t.gate),
                ["access", "agent_private"] => json!(t.access.agent_private),
                ["access", "approver"] => plain(&t.access.approver),
                _ => return None,
            }
        }
    })
}

/// Where no layer set a field: its effective value above the layer being merged, and the
/// layer it comes from (`config` for the configuration and the defaults).
type Floor<'a> = &'a dyn Fn(&str) -> Option<(Value, String)>;

/// The pseudo-layer of a value the configuration or a default supplies.
const CONFIG: &str = "config";

/// The `upper` of a conflict that is not of one layer's declaration but of the value that
/// runs above the lower layer, which the layers above it combine into.
pub const COMBINED: &str = "combined";

/// The redaction categories a layer turns on: those its `redaction.categories` lists and
/// those it gives an action (`redaction.actions.<category>`; the compiler turns a category
/// with an action on). `list` is the layer's declared list and `actions` the paths of the
/// fields it sets.
fn categories_on<'a>(list: &Value, actions: impl Iterator<Item = &'a String>) -> Value {
    let mut on = items(list);
    for c in actions.filter_map(|p| p.strip_prefix("redaction.actions.")) {
        if !on.iter().any(|x| x == c) {
            on.push(c.to_string());
        }
    }
    json!(on)
}

/// What the layers merged so far set: each field's value and the layer it is from.
#[derive(Debug, Clone, Default)]
struct Stack {
    /// The running value of each field: what compiles. A list may be the union or the
    /// intersection of what several layers declared.
    fields: BTreeMap<String, (Value, String)>,
    /// Every value a layer declared itself, by field, in layer order: what the conflict
    /// report compares pair by pair. Two layers that declare the same value do not conflict,
    /// whatever a layer between them added to the running value.
    set: BTreeMap<String, Vec<(String, Value)>>,
}

impl Stack {
    /// [`Stack::apply_over`] with nothing implied above the layer (the org layer: what the
    /// configuration supplies is held by its own compilation).
    fn apply(&mut self, label: &str, fields: &BTreeMap<String, Value>, mode: Mode, org: bool, tuning: bool) -> Vec<PolicyConflict> {
        self.apply_over(label, fields, mode, org, tuning, &|_| None)
    }

    /// Merge a layer's fields over the layers above it, by each field's rule. Without `tuning`
    /// only its governance fields are merged. A field no layer above set is compared with its
    /// effective value there (`floor`): a lower layer never loosens what a layer above it
    /// set by implication either (PR-1).
    ///
    /// Two things are decided here, from different values. Whether the layer loosens what is
    /// above it (refused, or overridden) is decided against the running value: the effective
    /// policy above the layer. The conflicts returned are pairs of layers, each from the two
    /// layers' declared values: one entry for every layer above that declared the field
    /// differently. Their `winner` and `effective` are filled in by [`Stack::settle`] once
    /// every layer is merged.
    ///
    /// `redaction.categories` is compared by what the layer turns on, not only by what it
    /// lists: a category the layer gives an action is on ([`categories_on`]), so a layer
    /// that lists fewer categories than the layer above and gives the others an action
    /// loosens nothing. The entries still carry the lists as declared.
    fn apply_over(&mut self, label: &str, fields: &BTreeMap<String, Value>, mode: Mode, org: bool, tuning: bool, floor: Floor<'_>) -> Vec<PolicyConflict> {
        let mut found = vec![];
        let (loosening, what) = match mode {
            Mode::Candidate => (ConflictRule::Refused, "so the spec is refused"),
            Mode::Active => (ConflictRule::Overridden, "so the upper value wins and the lower layer's has no effect"),
        };
        for (path, lower) in fields {
            let c = class(path);
            if (c == Class::OrgOnly && !org) || (c == Class::Tuning && !tuning && !org) {
                continue;
            }
            let earlier = self.set.get(path).cloned().unwrap_or_default();
            self.set.entry(path.clone()).or_default().push((label.to_string(), lower.clone()));
            let pair = |upper: &str, upper_value: &Value, rule: ConflictRule, reason: String| PolicyConflict {
                path: path.clone(),
                upper: upper.to_string(),
                upper_value: upper_value.clone(),
                lower: label.to_string(),
                lower_value: lower.clone(),
                rule,
                // Until the merge is settled: the pair's own.
                winner: if matches!(rule, ConflictRule::Refused | ConflictRule::Overridden) { upper.to_string() } else { label.to_string() },
                effective: lower.clone(),
                reason,
                potential: false,
            };
            // What the layer's value amounts to when it is compared: for the category list,
            // every category the layer turns on.
            let amounts = (path == "redaction.categories").then(|| categories_on(lower, fields.keys()));
            let lower_on = amounts.as_ref().unwrap_or(lower);
            let Some((upper, from)) = self.fields.get(path).cloned() else {
                // No layer above set it. What runs there is still an upper value: one the
                // lower layer would loosen is kept, and the attempt is a conflict with the
                // layer that value is from.
                let over = floor(path).map(|(upper, from)| (compare(c, &upper, lower_on), upper, from));
                let Some((Cmp::Looser(e), upper, from)) = over else {
                    self.fields.insert(path.clone(), (lower.clone(), label.to_string()));
                    continue;
                };
                // The configuration's own values are held by the layer's compilation
                // (`compile` refuses a spec that loosens governance); kept here all the same.
                if from != CONFIG {
                    found.push(pair(
                        &from,
                        &upper,
                        loosening,
                        format!(
                            "a governance setting: the {from} layer sets it by implication (a redaction category listed without an action is redacted), the {label} layer would loosen that, and a lower layer may only tighten (PR-1), {what}"
                        ),
                    ));
                }
                self.fields.insert(path.clone(), (e, from));
                continue;
            };
            // The decision, against what runs above the layer.
            let running = compare(c, &upper, lower_on);
            let loosens = matches!(running, Cmp::Looser(_));
            match &running {
                Cmp::Same => {}
                Cmp::Tighter(e) => {
                    self.fields.insert(path.clone(), (e.clone(), label.to_string()));
                }
                Cmp::Specific => {
                    self.fields.insert(path.clone(), (lower.clone(), label.to_string()));
                }
                Cmp::Looser(e) => {
                    self.fields.insert(path.clone(), (e.clone(), from.clone()));
                }
            }
            // The report: this layer against every layer above that declared the field.
            let mut pairs = vec![];
            for (other, value) in &earlier {
                let (rule, reason) = match compare(c, value, lower_on) {
                    Cmp::Same => continue,
                    Cmp::Specific => (ConflictRule::MostSpecific, format!("a tuning setting: the most specific layer wins, and the {label} layer is more specific than the {other} layer")),
                    Cmp::Tighter(_) => (ConflictRule::Strictest, format!("a governance setting: the stricter value wins, and the {label} layer's is stricter than the {other} layer's")),
                    Cmp::Looser(_) if loosens => match mode {
                        Mode::Candidate => (
                            ConflictRule::Refused,
                            format!("a governance setting: the {label} layer would loosen what the {other} layer sets, and a lower layer may only tighten (PR-1), so the spec is refused"),
                        ),
                        Mode::Active => (
                            ConflictRule::Overridden,
                            format!("a governance setting: the {label} layer is looser than the {other} layer, so the {other} layer's value wins and the {label} layer's has no effect"),
                        ),
                    },
                    // Looser than what that layer declared, which does not run itself (a
                    // layer above it overrides it): against what does run above this layer,
                    // this layer's value stands.
                    Cmp::Looser(_) => (
                        ConflictRule::Strictest,
                        format!("a governance setting: the {other} layer's own value does not run (a layer above it overrides it), and the {label} layer's is not looser than what runs above it"),
                    ),
                };
                pairs.push(pair(other, value, rule, reason));
            }
            // The decision is never without its entry: where no declared value alone shows
            // the loosening (the running value combines several), it is reported as an entry
            // of its own, against the running value and named as that ([`COMBINED`]): no
            // layer declared that value, so it is not shown as one's, and every declared
            // pair stays as it is.
            if loosens && !pairs.iter().any(|p| p.rule == loosening) {
                pairs.push(pair(
                    COMBINED,
                    &upper,
                    loosening,
                    format!(
                        "a governance setting: the {label} layer would loosen the value that runs above it, which the layers above it combine into (no one layer declares it; the {from} layer changed it last), and a lower layer may only tighten (PR-1), {what}"
                    ),
                ));
            }
            found.extend(pairs);
        }
        found
    }

    /// The actions a layer sets by listing a category without one ([`actions_turned_on`]), where a
    /// layer above gave the category a weaker action. A stronger one above stands: a list says
    /// that a category is on, not that it is to be treated more mildly.
    fn tighten_actions(&mut self, label: &str, actions: &BTreeMap<String, Value>) -> Vec<PolicyConflict> {
        let mut found = vec![];
        for (path, action) in actions {
            let Some((upper, _)) = self.fields.get(path) else { continue };
            if !matches!(compare(Class::Action, upper, action), Cmp::Tighter(_)) {
                continue;
            }
            for (other, value) in self.set.get(path).into_iter().flatten() {
                if matches!(compare(Class::Action, value, action), Cmp::Tighter(_)) {
                    found.push(PolicyConflict {
                        path: path.clone(),
                        upper: other.clone(),
                        upper_value: value.clone(),
                        lower: label.to_string(),
                        lower_value: action.clone(),
                        rule: ConflictRule::Strictest,
                        winner: label.to_string(),
                        effective: action.clone(),
                        reason: format!(
                            "a governance setting: the {label} layer lists the category without an action, which is stricter than the {other} layer's, and the stricter value wins"
                        ),
                        potential: false,
                    });
                }
            }
            self.fields.insert(path.clone(), (action.clone(), label.to_string()));
            self.set.entry(path.clone()).or_default().push((label.to_string(), action.clone()));
        }
        found
    }

    /// Fill in each conflict's `winner` and `effective` from the merge as it ended: the layer
    /// whose value runs for the caller the layers were merged for, and that value as the
    /// policy compiled from the merge (`body`) has it: what the effective policy's `fields`
    /// show, a list in the compiler's order, not the merged spec's own. The pair's two
    /// values and its rule stay those of the pair.
    fn settle(&self, body: &CompiledBody, conflicts: &mut [PolicyConflict]) {
        let mut leaves = BTreeMap::new();
        flatten("", &plain(body), &mut leaves);
        for c in conflicts {
            let Some((value, from)) = self.fields.get(&c.path) else { continue };
            // An entry against the combined value has no layer of its own above it.
            if *from != c.winner && c.upper != COMBINED {
                c.reason.push_str(&format!("; of the layers merged for the caller, the {from} layer's value runs"));
            }
            c.winner = from.clone();
            c.effective = compiled_value(body, &leaves, &c.path).unwrap_or_else(|| value.clone());
        }
    }

    /// The merged fields as one spec for the tenant, to be compiled like any other.
    fn spec(&self, tenant: &str) -> Result<PolicySpec, Vec<Violation>> {
        spec_of(tenant, self.fields.iter().map(|(path, (v, _))| (path, v)))
    }
}

/// Fields by dotted path ([`spec_fields`]) as a spec of the tenant.
fn spec_of<'a>(tenant: &str, fields: impl Iterator<Item = (&'a String, &'a Value)>) -> Result<PolicySpec, Vec<Violation>> {
    let bad = |m: String| vec![Violation { path: "layers".into(), rule: "format".into(), message: m }];
    let mut root = serde_json::Map::new();
    for (path, v) in fields {
        let mut parts: Vec<&str> = path.split('.').collect();
        let leaf = parts.pop().unwrap_or_default();
        let mut at = &mut root;
        for p in parts {
            at = at.entry(p.to_string()).or_insert_with(|| json!({})).as_object_mut().ok_or_else(|| bad(format!("{path} is set both as a value and as a section")))?;
        }
        at.insert(leaf.to_string(), v.clone());
    }
    root.insert("name".into(), json!("effective"));
    root.insert("scope".into(), json!({ "tenant": tenant }));
    serde_json::from_value(Value::Object(root)).map_err(|e| bad(format!("the merged layers can't be read as a spec: {e}")))
}

/// `fields` compiled alone as the layer of `of`: its team or agent, its tenant and its format,
/// which no retry makes valid.
fn compile_fields(cfg: &Config, tenant: &str, of: &LayerSpec, fields: &BTreeMap<String, Value>) -> Result<CompiledPolicy, Vec<Violation>> {
    let mut spec = spec_of(tenant, fields.iter())?;
    (spec.format, spec.scope) = (of.spec.format, of.spec.scope.clone());
    LayerSpec { team: of.team.clone(), agent: of.agent.clone(), spec }.compile(cfg, tenant, None)
}

/// A layer's fields with each governance field that is looser than `config`, the policy the
/// configuration gives, brought to it: a list by what both ask for, any other setting to the
/// configuration's value. A field that has nothing in common with the configuration's stays as it
/// is, and does not compile.
fn held_to(config: &CompiledBody, fields: &BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    let mut leaves = BTreeMap::new();
    flatten("", &plain(config), &mut leaves);
    let mut out = fields.clone();
    for (path, value) in out.iter_mut() {
        let c = class(path);
        if matches!(c, Class::Tuning | Class::OrgOnly) {
            continue;
        }
        let Some(own) = implied(config, path).or_else(|| compiled_value(config, &leaves, path)) else { continue };
        if c == Class::Narrow && !items(value).iter().any(|x| items(&own).contains(x)) {
            continue;
        }
        let amounts = (path == "redaction.categories").then(|| categories_on(value, fields.keys()));
        if let Cmp::Looser(e) = compare(c, &own, amounts.as_ref().unwrap_or(value)) {
            *value = e;
        }
    }
    out
}

/// The actions a layer sets by listing a category without giving it one: what its policy does with
/// the category when compiled alone.
fn actions_turned_on(alone: &CompiledBody, fields: &BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    let listed = fields.get("redaction.categories").map(items).unwrap_or_default();
    let paths = listed.into_iter().map(|c| format!("redaction.actions.{c}")).filter(|p| !fields.contains_key(p));
    paths.filter_map(|p| implied(alone, &p).map(|v| (p, v))).collect()
}

/// A spec field's value in a compiled policy, by the spec's path: `leaves` is the compiled
/// body flattened, as the effective policy's `fields` list it. None where the compiled
/// policy has no value at the path (a category that is off has no action).
fn compiled_value(body: &CompiledBody, leaves: &BTreeMap<String, Value>, path: &str) -> Option<Value> {
    match path {
        // The spec's `language.enabled` compiles to `languages`.
        "language.enabled" => body.languages.as_ref().map(|l| json!(l)),
        // A category that is on without an action of its own is redacted.
        p if p.starts_with("redaction.actions.") => implied(body, p),
        p => leaves.get(p).cloned(),
    }
}

/// A team or agent layer to merge.
#[derive(Clone)]
pub(crate) struct Link<'a> {
    pub label: String,
    pub spec: &'a LayerSpec,
    pub version: Option<u32>,
    pub mode: Mode,
}

/// What of a layer is not in the merged policy as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Left {
    /// These settings of the tenant's policy, which do not compile here any more.
    Settings(Vec<String>),
    /// Its tuning settings.
    Tuning,
    /// What is looser than the configuration is now: the configuration's value runs.
    Looser,
    /// All of it, its restrictions included.
    Whole,
}

/// A layer that was not merged as written.
pub(crate) struct Problem {
    pub label: String,
    pub left: Left,
    pub violations: Vec<Violation>,
}

impl Problem {
    pub(crate) fn text(&self) -> String {
        if let Left::Settings(names) = &self.left {
            return format!("the {} layer no longer compiles under the current governance or this version, so it runs without {}", self.label, names.join(", "));
        }
        let why: Vec<String> = self.violations.iter().map(|v| v.to_string()).collect();
        let what = match (&self.left, self.lost()) {
            (Left::Tuning, _) => "its tuning settings are not applied, its governance settings are",
            (Left::Looser, _) => "where it is looser than the configuration, the configuration's value runs",
            (Left::Whole, true) => "the requests of its callers are refused rather than run without its restrictions",
            (Left::Whole | Left::Settings(_), _) => "it is not applied",
        };
        format!("the {} layer does not compile over the layers above it, so {what}: {}", self.label, why.join("; "))
    }

    /// Whether restrictions of a team or an agent are missing from the merged policy. (The tenant's
    /// own policy, where it no longer compiles, runs without the settings that do not, as in the
    /// open source engine.)
    pub(crate) fn lost(&self) -> bool {
        self.left == Left::Whole && self.label != "org"
    }
}

/// The policy merged from the org spec and the layers under it.
pub(crate) struct Effective {
    pub policy: CompiledPolicy,
    /// For each field of the compiled policy that a layer changed, the last layer that did.
    pub origins: BTreeMap<String, String>,
    /// Every pair of the merged layers that declared a field differently, with the rule
    /// between the two and, as `winner` and `effective`, what runs for the caller.
    pub conflicts: Vec<PolicyConflict>,
    pub problems: Vec<Problem>,
}

fn note_origins(origins: &mut BTreeMap<String, String>, before: &CompiledBody, after: &CompiledBody, label: &str) {
    for c in diff(before, after) {
        if !c.path.starts_with("spec") && !c.path.starts_with("layers") {
            origins.insert(c.path, label.to_string());
        }
    }
}

/// The tenant's policy that the layers are merged over.
#[derive(Clone, Copy)]
pub(crate) struct Org<'a> {
    pub spec: &'a LayerSpec,
    pub version: Option<u32>,
    /// What runs of an active version that no longer compiles whole; `spec` holds the settings kept.
    pub kept: Option<&'a CompiledPolicy>,
}

/// Merge the org spec (absent: the configuration) and the given layers, top down, and compile
/// the result under governance. A layer that does not compile is left out: the rest still runs,
/// and the problem is returned.
pub(crate) fn effective(cfg: &Config, tenant: &str, org: Option<Org<'_>>, links: &[Link<'_>]) -> Effective {
    let mut base = default_policy(cfg, tenant);
    let (mut stack, mut origins, mut problems) = (Stack::default(), BTreeMap::new(), vec![]);
    if let Some(Org { spec, version, kept }) = org {
        if let Some(k) = kept {
            problems.push(Problem { label: "org".into(), left: Left::Settings(k.left_out.clone()), violations: vec![] });
        }
        match kept.map_or_else(|| spec.compile(cfg, tenant, version), |k| Ok(k.clone())) {
            Ok(c) => {
                stack.apply("org", &spec_fields(spec), Mode::Active, true, true);
                note_origins(&mut origins, &base.policy, &c.policy, "org");
                base = c;
            }
            Err(v) => problems.push(Problem { label: "org".into(), left: Left::Whole, violations: v }),
        }
    }
    let mut current = base.policy.clone();
    let (mut refs, mut conflicts) = (vec![], vec![]);
    for l in links {
        let mut fields = spec_fields(l.spec);
        let mut alone = l.spec.compile(cfg, tenant, l.version);
        if l.mode == Mode::Active {
            // A layer that compiled when it was approved and does not under the configuration as it
            // is now: what it restricts still runs, with the configuration's value where the layer
            // is now looser, and without its tuning if that is what does not compile.
            if let Err(v) = &alone {
                let was = v.clone();
                let held = held_to(&default_policy(cfg, tenant).policy, &fields);
                alone = compile_fields(cfg, tenant, l.spec, &held);
                if alone.is_ok() {
                    fields = held;
                    problems.push(Problem { label: l.label.clone(), left: Left::Looser, violations: was });
                } else {
                    let strict: BTreeMap<_, _> = held.into_iter().filter(|(p, _)| class(p) != Class::Tuning).collect();
                    alone = compile_fields(cfg, tenant, l.spec, &strict);
                    if alone.is_ok() {
                        fields = strict;
                        problems.push(Problem { label: l.label.clone(), left: Left::Tuning, violations: was });
                    }
                }
            }
        }
        let alone = match alone {
            Ok(c) => c.policy,
            Err(v) => {
                problems.push(Problem { label: l.label.clone(), left: Left::Whole, violations: v });
                continue;
            }
        };
        let turned_on = actions_turned_on(&alone, &fields);
        // Tuning settings of two layers can be valid each and invalid together (both search
        // weights 0). The layer's governance settings are then still merged: what tightens is
        // never dropped because of what tunes.
        let mut merged = None;
        for tuning in [true, false] {
            let mut trial = stack.clone();
            // A field no layer above set is compared with what runs above this layer: the
            // policy compiled so far, and the layer that last changed the field in it (a
            // category's implied action is from the layer that turned the category on).
            let floor = |path: &str| {
                let from = origins.get(path).or_else(|| path.starts_with("redaction.actions.").then(|| origins.get("redaction.categories")).flatten());
                implied(&current, path).map(|v| (v, from.cloned().unwrap_or_else(|| CONFIG.to_string())))
            };
            let mut found = trial.apply_over(&l.label, &fields, l.mode, false, tuning, &floor);
            found.extend(trial.tighten_actions(&l.label, &turned_on));
            match trial.spec(tenant).and_then(|s| compile(&s, cfg, tenant, None)) {
                Ok(c) => {
                    merged = Some((trial, found, c));
                    break;
                }
                Err(v) => problems.push(Problem { label: l.label.clone(), left: if tuning { Left::Tuning } else { Left::Whole }, violations: v }),
            }
        }
        let Some((trial, found, c)) = merged else { continue };
        note_origins(&mut origins, &current, &c.policy, &l.label);
        stack = trial;
        conflicts.extend(found);
        current = c.policy;
        refs.push(json!(LayerRef { layer: l.label.clone(), name: l.spec.spec.name.clone(), version: l.version, spec_hash: l.spec.hash() }));
    }
    stack.settle(&current, &mut conflicts);
    if refs.is_empty() {
        return Effective { policy: base, origins, conflicts, problems };
    }
    // The merged policy names the org spec it stands on and the layers over it.
    current.spec = base.policy.spec.clone();
    current.layers = refs;
    Effective { policy: CompiledPolicy::new(current), origins, conflicts, problems }
}

#[cfg(test)]
mod tests {
    use super::*;
    use memhouse_core::config::Admission;
    use memhouse_core::policy::{Approver, Partition};

    fn spec(scope: &str, extra: &str) -> LayerSpec {
        LayerSpec::parse(&format!("name = \"t\"\n[scope]\ntenant = \"acme\"\n{scope}\n{extra}")).unwrap()
    }

    const TEAM: &str = "team = \"support\"";
    const AGENT: &str = "agent = \"agent:bot\"";

    /// A spec for a layer compiled on its own.
    fn compile(s: &LayerSpec, cfg: &Config, tenant: &str, version: Option<u32>) -> Result<CompiledPolicy, Vec<Violation>> {
        s.compile(cfg, tenant, version)
    }

    #[test]
    fn looser_settings_are_told_from_stricter_ones() {
        let l = |path: &str, from: Value, to: Value| looser(path, &from, &to);
        assert!(l("write_gate.admission", json!("review"), json!("auto")) && !l("write_gate.admission", json!("auto"), json!("review")));
        assert!(l("redaction.categories", json!(["secret", "card"]), json!(["secret"])) && !l("redaction.categories", json!(["secret"]), json!(["secret", "card"])));
        assert!(l("recall.denied_labels", json!(["hr"]), json!([])) && l("memory_types.allowed", json!(["semantic"]), json!(["semantic", "document"])));
        assert!(l("write_gate.max_content_chars", json!(100), json!(200)) && !l("write_gate.max_content_chars", json!(200), json!(100)));
        assert!(l("recall.audit_reads", json!(true), json!(false)) && l("types.semantic.gate", json!("confirmation"), json!("full")));
        assert!(
            l("redaction.actions.card", json!("reject"), Value::Null)
                && l("redaction.actions.card", Value::Null, json!("mask"))
                && !l("redaction.actions.card", Value::Null, json!("reject"))
        );
        assert!(
            l("retention.episodic_days", json!(30), json!(90)) && l("types.semantic.retention_days", json!(30), json!(0)) && !l("retention.episodic_days", json!(90), json!(30))
        );
        assert!(!l("ranking.default_k", json!(8), json!(20)) && !l("retention.working_ttl_secs", json!(60), json!(600)));
    }

    /// Settings whose order the values alone do not tell.
    #[test]
    fn a_loosening_is_told_by_the_policies_around_it() {
        let mut cfg = Config::default();
        cfg.language.enabled = vec!["en".into(), "de".into()];
        let compiled = |extra: &str| compile(&spec("", extra), &cfg, "acme", None).unwrap().policy;
        let loosened = |a: &str, b: &str| {
            let (a, b) = (compiled(a), compiled(b));
            diff(&a, &b).iter().filter(|c| loosens(c, &a, &b, &cfg.language.enabled)).map(|c| c.path.clone()).collect::<Vec<_>>()
        };
        let scope = |days: u32| format!("[[retention.scopes]]\nlevel = \"user\"\nvalue = \"ada\"\nkind = \"semantic\"\ndays = {days}\n");
        assert_eq!(loosened(&scope(7), &scope(30)), vec!["retention.scopes"]);
        assert_eq!(loosened(&scope(7), &scope(0)), vec!["retention.scopes"]);
        assert!(loosened(&scope(30), &scope(7)).is_empty() && loosened(&scope(0), &scope(7)).is_empty());
        // Without its rule the scope's records are kept as long as their type's: for ever.
        assert_eq!(loosened(&scope(7), ""), vec!["retention.scopes"]);
        assert!(loosened("", &scope(7)).is_empty());
        // The rule that kept ada's records of the legal team was the team's, not the type's.
        let rule = |level: &str, value: &str, days: u32| format!("[[retention.scopes]]\nlevel = \"{level}\"\nvalue = \"{value}\"\nkind = \"semantic\"\ndays = {days}\n");
        let legal = rule("team", "legal", 7);
        assert_eq!(loosened(&legal, &format!("{legal}{}", scope(30))), vec!["retention.scopes"]);
        assert!(loosened(&legal, &format!("{legal}{}", scope(3))).is_empty());
        // A rule that a more specific one hides keeps nothing that the other does not.
        let hidden = |days: u32| format!("{}{}", scope(3), rule("user", "bob", days));
        assert!(loosened(&hidden(30), &hidden(7)).is_empty());
        assert_eq!(loosened(&hidden(7), &hidden(30)), vec!["retention.scopes"]);
        // A type kept longer is that field's loosening, not one of the rules, which are stricter.
        let typed = |days: u32| format!("[types.semantic]\nretention_days = {days}\n");
        assert_eq!(loosened(&format!("{}{legal}", typed(30)), &format!("{}{}", typed(90), rule("team", "legal", 3))), vec!["types.semantic.retention_days"]);
        // Without ada's rule the team's keeps her records there: longer, and elsewhere for ever.
        assert_eq!(loosened(&format!("{legal}{}", scope(3)), &legal), vec!["retention.scopes"]);

        // The compiled list of languages; without one, every language the server reads.
        let all = cfg.language.enabled.clone();
        let langs = |l: &[String]| format!("[language]\nenabled = {}\n", json!(l));
        assert_eq!(loosened(&langs(&all[..1]), &langs(&all)), vec!["languages"]);
        assert_eq!(loosened(&langs(&all[..1]), ""), vec!["languages"]);
        assert!(loosened("", &langs(&all[..1])).is_empty() && loosened(&langs(&all), "").is_empty() && loosened("", &langs(&all)).is_empty());

        // A category that was off is masked from now on, which is stricter; one that was redacted is not.
        let phone = "[redaction]\ncategories = [\"secret\", \"card\", \"ssn\", \"iban\", \"phone\"]\n";
        let masked = format!("{phone}actions = {{ phone = \"mask\" }}\n");
        assert!(loosened("", &masked).is_empty());
        assert_eq!(loosened(phone, &masked), vec!["redaction.actions.phone"]);
    }

    fn effective(cfg: &Config, tenant: &str, org: Option<(&LayerSpec, Option<u32>)>, links: &[Link<'_>]) -> Effective {
        super::effective(cfg, tenant, org.map(|(spec, version)| Org { spec, version, kept: None }), links)
    }

    fn link<'a>(label: &str, spec: &'a LayerSpec, mode: Mode) -> Link<'a> {
        Link { label: label.into(), spec, version: Some(2), mode }
    }

    fn rule_of<'a>(c: &'a [PolicyConflict], path: &str) -> &'a PolicyConflict {
        c.iter().find(|c| c.path == path).unwrap_or_else(|| panic!("no conflict on {path} in {c:?}"))
    }

    /// Without layers the merge is the tenant's policy itself: same body, same version.
    #[test]
    fn no_layers_is_the_policy_as_before() {
        let cfg = Config::default();
        let none = effective(&cfg, "acme", None, &[]);
        assert_eq!(none.policy, default_policy(&cfg, "acme"));
        let org = spec("", "[ranking]\nrecency_weight = 0.3\n[recall]\ndenied_labels = [\"hr\"]");
        let e = effective(&cfg, "acme", Some((&org, Some(4))), &[]);
        assert_eq!(e.policy, compile(&org, &cfg, "acme", Some(4)).unwrap());
        assert!(e.conflicts.is_empty() && e.problems.is_empty());
        assert_eq!(e.origins.get("ranking.recency_weight").map(String::as_str), Some("org"));
        // A layer that sets nothing changes no setting, and is still named.
        let empty = spec(TEAM, "");
        let l = effective(&cfg, "acme", Some((&org, Some(4))), &[link("team:support", &empty, Mode::Active)]);
        assert!(diff(&e.policy.policy, &l.policy.policy).iter().all(|c| c.path.starts_with("layers")));
        assert!(l.policy.version.starts_with("layers-") && l.policy.policy.spec == e.policy.policy.spec);
    }

    /// Governance fields: the strictest value wins, one rule per kind of field.
    #[test]
    fn governance_fields_take_the_strictest() {
        let mut cfg = Config::default();
        cfg.governance.actions.insert("card".into(), memhouse_core::config::RedactAction::Mask);
        let org = spec(
            "",
            "[memory_types]\nallowed = [\"semantic\", \"preference\", \"episodic\"]\n[write_gate]\nadmission = \"auto\"\nmax_content_chars = 4000\nuntrusted_sources = [\"web:*\"]\n\
             [redaction]\ncategories = [\"secret\", \"card\", \"ssn\", \"iban\", \"email\"]\n[redaction.actions]\ncard = \"redact\"\n[recall]\ndenied_labels = [\"hr\"]\naudit_reads = false\n\
             [types.semantic]\ngate = \"full\"\n[types.semantic.access]\nagent_private = false\napprover = \"reviewer\"",
        );
        let team = spec(
            TEAM,
            "[memory_types]\nallowed = [\"semantic\", \"preference\"]\n[write_gate]\nadmission = \"review\"\nmax_content_chars = 2000\nuntrusted_sources = [\"web:*\", \"import:*\"]\n\
             [redaction]\ncategories = [\"secret\", \"card\", \"ssn\", \"iban\", \"email\", \"phone\"]\n[redaction.actions]\ncard = \"reject\"\n[recall]\ndenied_labels = [\"hr\", \"legal\"]\naudit_reads = true\n\
             [types.semantic]\ngate = \"confirmation\"\n[types.semantic.access]\nagent_private = true\napprover = \"admin\"",
        );
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &team, Mode::Candidate)]);
        assert!(e.problems.is_empty());
        let p = &e.policy.policy;
        assert_eq!(p.memory_types.allowed, vec![MemoryKind::Semantic, MemoryKind::Preference]);
        assert_eq!((p.write_gate.admission, p.write_gate.max_content_chars), (Admission::Review, 2000));
        assert_eq!(p.write_gate.untrusted_sources, vec!["import:*", "web:*"]);
        assert!(p.redaction.rules().contains(&"phone".to_string()) && p.redaction.rules().contains(&"card:reject".to_string()));
        assert_eq!((p.recall.denied_labels.clone(), p.recall.audit_reads), (vec!["hr".to_string(), "legal".to_string()], true));
        assert_eq!((p.types.semantic.gate, p.types.semantic.access.agent_private, p.types.semantic.access.approver), (TypeGate::Confirmation, true, Approver::Admin));
        // Every field both layers set differently is reported, each won by the stricter layer.
        let paths = [
            "memory_types.allowed",
            "write_gate.admission",
            "write_gate.max_content_chars",
            "write_gate.untrusted_sources",
            "redaction.categories",
            "redaction.actions.card",
            "recall.denied_labels",
            "recall.audit_reads",
            "types.semantic.gate",
            "types.semantic.access.agent_private",
            "types.semantic.access.approver",
        ];
        assert_eq!(e.conflicts.len(), paths.len(), "{:#?}", e.conflicts);
        for path in paths {
            let c = rule_of(&e.conflicts, path);
            assert_eq!((c.rule, c.winner.as_str(), c.upper.as_str(), c.lower.as_str()), (ConflictRule::Strictest, "team:support", "org", "team:support"), "{path}");
            assert!(!c.reason.is_empty());
            // The winner's value, as the compiled policy has it (finding 4907425678): the
            // same items in the compiler's order where it is a list.
            let sorted = |v: &Value| {
                let mut i = items(v);
                i.sort();
                i
            };
            if c.lower_value.is_array() {
                assert_eq!(sorted(&c.effective), sorted(&c.lower_value), "{path}");
            } else {
                assert_eq!(c.effective, c.lower_value, "{path}");
            }
        }
        // The team wrote `["web:*", "import:*"]`; the policy, and so the report, has them sorted.
        assert_eq!(rule_of(&e.conflicts, "write_gate.untrusted_sources").lower_value, json!(["web:*", "import:*"]));
        assert_eq!(rule_of(&e.conflicts, "write_gate.untrusted_sources").effective, json!(["import:*", "web:*"]));
        assert_eq!(e.origins.get("write_gate.max_content_chars").map(String::as_str), Some("team:support"));
        // Equal values are no conflict.
        let same = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &spec(TEAM, "[write_gate]\nmax_content_chars = 4000"), Mode::Candidate)]);
        assert!(same.conflicts.is_empty());
    }

    /// A lower layer that would loosen a layer above it: refused when it is the one compiled,
    /// overridden when it is already active. The upper value runs either way.
    #[test]
    fn loosening_is_refused_or_overridden_never_applied() {
        let cfg = Config::default();
        let org = spec(
            "",
            "[memory_types]\nallowed = [\"semantic\", \"preference\"]\n[write_gate]\nadmission = \"review\"\nmax_content_chars = 2000\n[recall]\ndenied_labels = [\"hr\"]\naudit_reads = true\n\
             [redaction.actions]\ncard = \"reject\"\n[types.preference]\ngate = \"confirmation\"\n[types.semantic.access]\nagent_private = true\napprover = \"admin\"",
        );
        let loose = spec(
            AGENT,
            "[memory_types]\nallowed = [\"semantic\", \"episodic\"]\n[write_gate]\nadmission = \"auto\"\nmax_content_chars = 8000\n[recall]\ndenied_labels = [\"legal\"]\naudit_reads = false\n\
             [redaction.actions]\ncard = \"redact\"\n[types.preference]\ngate = \"explicit\"\n[types.semantic.access]\nagent_private = false\napprover = \"reviewer\"",
        );
        let paths = [
            "memory_types.allowed",
            "write_gate.admission",
            "write_gate.max_content_chars",
            "recall.denied_labels",
            "recall.audit_reads",
            "redaction.actions.card",
            "types.preference.gate",
            "types.semantic.access.agent_private",
            "types.semantic.access.approver",
        ];
        for (mode, rule) in [(Mode::Candidate, ConflictRule::Refused), (Mode::Active, ConflictRule::Overridden)] {
            let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("agent:agent:bot", &loose, mode)]);
            assert_eq!(e.conflicts.len(), paths.len(), "{:#?}", e.conflicts);
            for path in paths {
                let c = rule_of(&e.conflicts, path);
                assert_eq!((c.rule, c.winner.as_str()), (rule, "org"), "{path}");
            }
            let p = &e.policy.policy;
            // What the agent may still narrow is narrowed; nothing is loosened.
            assert_eq!(p.memory_types.allowed, vec![MemoryKind::Semantic]);
            assert_eq!((p.write_gate.admission, p.write_gate.max_content_chars, p.recall.audit_reads), (Admission::Review, 2000, true));
            assert_eq!(p.recall.denied_labels, vec!["hr", "legal"]);
            assert!(p.redaction.rules().contains(&"card:reject".to_string()));
            assert_eq!((p.types.preference.gate, p.types.semantic.access.agent_private, p.types.semantic.access.approver), (TypeGate::Confirmation, true, Approver::Admin));
        }
        // `full` judges statements as `explicit` does but commits a first inferred signal: it
        // does not replace it, in either direction of strictness.
        assert!(matches!(compare(Class::Gate, &json!("explicit"), &json!("full")), Cmp::Looser(_)));
        assert!(matches!(compare(Class::Gate, &json!("full"), &json!("explicit")), Cmp::Tighter(_)));
        // A lower layer that shares no kind with the upper one changes nothing.
        assert!(matches!(compare(Class::Narrow, &json!(["semantic"]), &json!(["episodic"])), Cmp::Looser(v) if v == json!(["semantic"])));
    }

    /// Tuning fields: the most specific layer that sets one wins, agent over team over org.
    #[test]
    fn tuning_fields_take_the_most_specific() {
        let cfg = Config::default();
        let org = spec(
            "",
            "[ranking]\nrecency_weight = 0.1\nvector_weight = 1.5\ndefault_k = 8\n[write_gate]\ndedup_threshold = 0.9\n[types.preference.access]\npartition = \"subject\"",
        );
        let team = spec(TEAM, "[ranking]\nrecency_weight = 0.3\ndefault_k = 12\n[types.preference.access]\npartition = \"author\"");
        let agent = spec(AGENT, "[ranking]\nrecency_weight = 0.5\n[write_gate]\ndedup_threshold = 0.95\ncorrections = false");
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &team, Mode::Active), link("agent:agent:bot", &agent, Mode::Candidate)]);
        let p = &e.policy.policy;
        assert_eq!((p.ranking.recency_weight, p.ranking.default_k, p.ranking.vector_weight), (0.5, 12, 1.5));
        assert_eq!((p.write_gate.dedup_threshold, p.write_gate.corrections, p.types.preference.access.partition), (0.95, false, Partition::Author));
        let c = rule_of(&e.conflicts, "ranking.default_k");
        assert_eq!((c.rule, c.winner.as_str(), c.upper.as_str()), (ConflictRule::MostSpecific, "team:support", "org"));
        // The agent's weight is a pair with each layer above that sets one: the team here.
        let c = e.conflicts.iter().find(|c| c.path == "ranking.recency_weight" && c.lower == "agent:agent:bot" && c.upper == "team:support").unwrap();
        assert_eq!(
            (c.rule, c.winner.as_str(), c.upper.as_str(), &c.upper_value, &c.effective),
            (ConflictRule::MostSpecific, "agent:agent:bot", "team:support", &json!(0.3), &json!(0.5))
        );
        assert_eq!(e.conflicts.len(), 6, "{:#?}", e.conflicts);
        assert_eq!(e.origins.get("ranking.recency_weight").map(String::as_str), Some("agent:agent:bot"));
        assert_eq!(e.origins.get("ranking.default_k").map(String::as_str), Some("team:support"));
        assert_eq!(e.origins.get("ranking.vector_weight").map(String::as_str), Some("org"));
        assert_eq!(e.policy.policy.layers.iter().map(|l| l["layer"].as_str().unwrap()).collect::<Vec<_>>(), vec!["team:support", "agent:agent:bot"]);
        // The merged policy differs from the tenant's and is its own version.
        assert!(e.policy.version.starts_with("layers-"));
        assert_ne!(e.policy.version, compile(&org, &cfg, "acme", Some(1)).unwrap().version);
    }

    /// `ranking.list_extra` is left out of a compiled body at 0: a layer that sets it to 0 over
    /// another's value still wins and is still reported with what runs.
    #[test]
    fn a_layer_can_turn_the_extra_memories_of_a_list_question_off() {
        let cfg = Config::default();
        let org = spec("", "[ranking]\nlist_extra = 5");
        for (n, runs) in [(0, 0), (9, 9)] {
            let team = spec(TEAM, &format!("[ranking]\nlist_extra = {n}"));
            let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &team, Mode::Active)]);
            assert_eq!(e.policy.policy.ranking.list_extra, runs);
            let c = rule_of(&e.conflicts, "ranking.list_extra");
            assert_eq!((c.rule, c.winner.as_str(), &c.effective), (ConflictRule::MostSpecific, "team:support", &json!(runs)));
            assert_eq!(e.origins.get("ranking.list_extra").map(String::as_str), Some("team:support"));
        }
    }

    /// The effective policy is what the report says: every conflict's `effective` value is the
    /// value of that field in the merged spec.
    #[test]
    fn the_report_and_the_merge_agree() {
        let cfg = Config::default();
        let org = spec("", "[write_gate]\nmax_content_chars = 4000\nadmission = \"review\"\n[ranking]\nrecency_weight = 0.1\n[recall]\ndenied_labels = [\"hr\"]");
        let team = spec(TEAM, "[write_gate]\nmax_content_chars = 3000\n[ranking]\nrecency_weight = 0.2\n[recall]\ndenied_labels = [\"hr\", \"legal\"]");
        let agent = spec(AGENT, "[write_gate]\nmax_content_chars = 9000\nadmission = \"auto\"\n[ranking]\nrecency_weight = 0.4");
        let mut stack = Stack::default();
        let mut all = stack.apply("org", &spec_fields(&org), Mode::Active, true, true);
        all.extend(stack.apply("team:support", &spec_fields(&team), Mode::Active, false, true));
        all.extend(stack.apply("agent:agent:bot", &spec_fields(&agent), Mode::Active, false, true));
        // Every pair that declares a field differently: three for the limit and the weight
        // (each of three layers sets one), one for the admission and one for the labels.
        assert_eq!(all.len(), 8, "{all:#?}");
        // Once the merge is settled, every entry's winner is the layer the stack's value for
        // its path is from, and its `effective` is that field of the policy compiled from
        // the merge: what `fields` of the effective policy shows (finding 4907425678).
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &team, Mode::Active), link("agent:agent:bot", &agent, Mode::Active)]);
        stack.settle(&e.policy.policy, &mut all);
        let mut shown = BTreeMap::new();
        flatten("", &plain(&e.policy.policy), &mut shown);
        for c in &all {
            assert_eq!((&shown[&c.path], &stack.fields[&c.path].1), (&c.effective, &c.winner), "{} between {} and {}", c.path, c.upper, c.lower);
        }
        assert_eq!(e.conflicts, all);
        let p = &e.policy.policy;
        assert_eq!((p.write_gate.max_content_chars, p.write_gate.admission, p.ranking.recency_weight), (3000, Admission::Review, 0.4));
        assert_eq!(rule_of(&all, "write_gate.admission").rule, ConflictRule::Overridden);
        let over = all.iter().find(|c| c.path == "write_gate.max_content_chars" && c.lower == "agent:agent:bot").unwrap();
        assert_eq!((over.rule, over.winner.as_str(), &over.effective), (ConflictRule::Overridden, "team:support", &json!(3000)));
    }

    /// Tuning settings that are valid each and invalid together leave the layer's governance
    /// settings applied, and so does a configuration that changed under it.
    #[test]
    fn a_layer_that_does_not_merge_still_tightens() {
        let cfg = Config::default();
        let org = spec("", "[ranking]\nkeyword_weight = 0");
        let team = spec(TEAM, "[ranking]\nvector_weight = 0\n[recall]\ndenied_labels = [\"legal\"]");
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &team, Mode::Active)]);
        assert_eq!(e.problems.len(), 1);
        assert!(e.problems[0].left.clone() == Left::Tuning && e.problems[0].text().contains("team:support"));
        assert_eq!(e.policy.policy.recall.denied_labels, vec!["legal"]);
        assert_eq!((e.policy.policy.ranking.keyword_weight, e.policy.policy.ranking.vector_weight), (0.0, cfg.memory.vector_weight));
        // The configuration changed after the layer was approved, and the layer no longer compiles on
        // its own. A label governance denies now joins the layer's; the layer's stays.
        let mut strict = Config::default();
        strict.governance.denied_labels = vec!["hr".into()];
        let e = effective(&strict, "acme", None, &[link("team:support", &team, Mode::Active)]);
        assert_eq!((e.problems.len(), e.problems[0].left.clone(), e.problems[0].lost()), (1, Left::Looser, false));
        assert_eq!(e.policy.policy.recall.denied_labels, vec!["hr", "legal"]);
        // Its tuning is what does not compile now: only that is left out.
        strict.memory.keyword_weight = 0.0;
        let e = effective(&strict, "acme", None, &[link("team:support", &team, Mode::Active)]);
        assert_eq!((e.problems.len(), e.problems[0].left.clone()), (1, Left::Tuning));
        assert_eq!(e.policy.policy.recall.denied_labels, vec!["hr", "legal"]);
        // A candidate is refused as it always was: nothing of it is brought to the configuration.
        let e = effective(&strict, "acme", None, &[link("team:support", &team, Mode::Candidate)]);
        assert!(e.problems.len() == 1 && e.problems[0].lost());
    }

    /// What is wrong with a stored layer beside its settings is not repaired: its callers are refused.
    #[test]
    fn a_layer_of_another_tenant_or_format_is_lost_not_retried() {
        let cfg = Config::default();
        let mut other = spec(TEAM, "[recall]\ndenied_labels = [\"legal\"]");
        other.spec.scope.tenant = "other".into();
        let mut newer = spec(TEAM, "[recall]\ndenied_labels = [\"legal\"]");
        newer.spec.format += 1;
        // A newer version knows the category. This one can read the layer and not enforce it.
        let category = spec(TEAM, "[redaction.actions]\npassport = \"reject\"");
        for (s, path) in [(other, "scope.tenant"), (newer, "format"), (category, "redaction.actions")] {
            let e = effective(&cfg, "acme", None, &[link("team:support", &s, Mode::Active)]);
            assert!(e.problems.len() == 1 && e.problems[0].lost(), "{path}");
            assert_eq!(e.problems[0].violations[0].path, path);
        }
    }

    /// A category a lower layer lists without an action is redacted in full, also where a layer
    /// above masks it; a layer above that rejects it still does.
    #[test]
    fn a_listed_category_tightens_the_action_above() {
        let mut cfg = Config::default();
        cfg.governance.redact = vec!["secret".into()];
        let team = spec(TEAM, "[redaction]\ncategories = [\"secret\", \"card\"]");
        for (above, runs) in [("mask", "card"), ("reject", "card:reject")] {
            let org = spec("", &format!("[redaction.actions]\ncard = \"{above}\""));
            for mode in [Mode::Candidate, Mode::Active] {
                let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &team, mode)]);
                assert_eq!(e.policy.policy.redaction.rules(), vec!["secret", runs], "{above}");
                let c = e.conflicts.iter().find(|c| c.path == "redaction.actions.card");
                assert_eq!(c.map(|c| (c.rule, c.winner.as_str(), &c.effective)), (above == "mask").then_some((ConflictRule::Strictest, "team:support", &json!("redact"))));
            }
        }
        // An agent under both does not weaken it again.
        let org = spec("", "[redaction.actions]\ncard = \"mask\"");
        let agent = spec(AGENT, "[redaction.actions]\ncard = \"mask\"");
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &team, Mode::Active), link("agent:agent:bot", &agent, Mode::Active)]);
        assert_eq!(e.policy.policy.redaction.rules(), vec!["secret", "card"]);
        assert!(e.conflicts.iter().any(|c| c.rule == ConflictRule::Overridden && c.upper == "team:support" && c.lower == "agent:agent:bot"), "{:#?}", e.conflicts);
    }

    /// Finding 4906373790: a category an upper layer lists in `redaction.categories` without
    /// an action is redacted, and a lower layer does not weaken that to `mask`: refused for a
    /// candidate, overridden for an active layer, redacted either way. Stricter is allowed.
    #[test]
    fn an_implied_redaction_action_is_not_loosened() {
        let mut cfg = Config::default();
        // Governance leaves `card` off, so a layer's own compilation has nothing to hold it to.
        cfg.governance.redact = vec!["secret".into()];
        let org = spec("", "[redaction]\ncategories = [\"secret\", \"card\"]");
        let mask = spec(TEAM, "[redaction.actions]\ncard = \"mask\"");
        assert!(compile(&mask, &cfg, "acme", None).is_ok(), "on its own the team's spec only tightens governance");
        for (mode, rule) in [(Mode::Candidate, ConflictRule::Refused), (Mode::Active, ConflictRule::Overridden)] {
            let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &mask, mode)]);
            assert_eq!(e.policy.policy.redaction.rules(), vec!["secret", "card"], "the card is redacted in full, not masked");
            let c = rule_of(&e.conflicts, "redaction.actions.card");
            assert_eq!((c.rule, c.upper.as_str(), &c.upper_value, c.winner.as_str(), &c.effective), (rule, "org", &json!("redact"), "org", &json!("redact")));
        }
        let reject = spec(TEAM, "[redaction.actions]\ncard = \"reject\"");
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &reject, Mode::Candidate)]);
        assert!(e.conflicts.is_empty() && e.problems.is_empty(), "{:?}", e.conflicts);
        assert_eq!(e.policy.policy.redaction.rules(), vec!["secret", "card:reject"]);
        // The same between a team and an agent: the implied action is the team's.
        let team = spec(TEAM, "[redaction]\ncategories = [\"secret\", \"phone\"]");
        let agent = spec(AGENT, "[redaction.actions]\nphone = \"mask\"");
        let e = effective(&cfg, "acme", None, &[link("team:support", &team, Mode::Active), link("agent:agent:bot", &agent, Mode::Candidate)]);
        let c = rule_of(&e.conflicts, "redaction.actions.phone");
        assert_eq!((c.rule, c.upper.as_str(), c.lower.as_str()), (ConflictRule::Refused, "team:support", "agent:agent:bot"));
        assert_eq!(e.policy.policy.redaction.rules(), vec!["secret", "phone"]);
        // A category no layer above turned on has no action to loosen: masking it tightens.
        let e = effective(&cfg, "acme", None, &[link("team:support", &mask, Mode::Candidate)]);
        assert!(e.conflicts.is_empty());
        assert_eq!(e.policy.policy.redaction.rules(), vec!["secret", "card:mask"]);
    }

    /// Every way `with` is weaker than `without`, over every strictest-wins setting of a
    /// compiled policy.
    fn weaker(without: &CompiledBody, with: &CompiledBody) -> Vec<String> {
        use memhouse_core::config::RedactAction;
        let mut out = vec![];
        let mut worse = |what: &str, bad: bool| {
            if bad {
                out.push(what.to_string());
            }
        };
        worse("memory_types.allowed", with.memory_types.allowed.iter().any(|k| !without.memory_types.allowed.contains(k)));
        worse(
            "language.enabled",
            match (&without.languages, &with.languages) {
                (Some(a), Some(b)) => b.iter().any(|l| !a.contains(l)),
                (Some(_), None) => true,
                _ => false,
            },
        );
        worse("write_gate.admission", without.write_gate.admission == Admission::Review && with.write_gate.admission != Admission::Review);
        worse("write_gate.max_content_chars", with.write_gate.max_content_chars > without.write_gate.max_content_chars);
        worse("write_gate.quarantine_injection", without.write_gate.quarantine_injection && !with.write_gate.quarantine_injection);
        worse("write_gate.untrusted_sources", without.write_gate.untrusted_sources.iter().any(|x| !with.write_gate.untrusted_sources.contains(x)));
        worse("recall.denied_labels", without.recall.denied_labels.iter().any(|x| !with.recall.denied_labels.contains(x)));
        worse("recall.audit_reads", without.recall.audit_reads && !with.recall.audit_reads);
        // Off, then mask < redact < reject.
        let action = |b: &CompiledBody, c: &str| b.redaction.categories.iter().any(|x| x == c).then(|| b.redaction.actions.get(c).copied().unwrap_or(RedactAction::Redact));
        for c in memhouse_core::gate::CATEGORIES {
            worse(&format!("redaction.{c}"), action(with, c) < action(without, c));
        }
        for kind in MemoryKind::ALL {
            let (a, b) = (without.types.of(kind), with.types.of(kind));
            let name = kind.as_str();
            worse(&format!("types.{name}.gate"), b.gate.strictness() < a.gate.strictness() || (a.gate.holds_signals() && !b.gate.holds_signals()));
            worse(&format!("types.{name}.access.agent_private"), a.access.agent_private && !b.access.agent_private);
            worse(&format!("types.{name}.access.approver"), a.access.approver == Approver::Admin && b.access.approver != Approver::Admin);
        }
        out
    }

    /// The merge table as a property (PR-1, POL-06): whatever the tenant's policy and a team's
    /// layer set, and whatever a layer under them sets, in either mode, no strictest-wins
    /// setting of the merged policy is weaker than it is without that layer. Every field of
    /// the table is here with looser and stricter values, set and left to what the
    /// configuration, a type's default or another setting implies.
    #[test]
    fn no_lower_layer_weakens_any_strictest_wins_setting() {
        let mut cfg = Config::default();
        // Room to tighten and to try to loosen: governance asks for little.
        cfg.governance.redact = vec!["secret".into()];
        cfg.language.enabled = vec!["en".into(), "de".into(), "fr".into()];
        // One section per entry, so any two entries of different sections join into one spec.
        let settings: &[(&str, &[&str])] = &[
            ("memory_types", &["allowed = [\"semantic\", \"preference\", \"episodic\"]", "allowed = [\"semantic\"]", "allowed = [\"episodic\", \"working\"]"]),
            ("language", &["enabled = [\"en\", \"de\"]", "enabled = [\"en\"]", "enabled = [\"de\", \"fr\"]"]),
            (
                "write_gate",
                &[
                    "admission = \"auto\"",
                    "admission = \"review\"",
                    "max_content_chars = 3000",
                    "max_content_chars = 500",
                    "quarantine_injection = true",
                    "untrusted_sources = [\"web:*\"]",
                    "untrusted_sources = [\"import:*\"]",
                    "untrusted_sources = [\"web:*\", \"import:*\"]",
                ],
            ),
            (
                "redaction",
                &[
                    "categories = [\"secret\", \"card\"]",
                    "categories = [\"secret\", \"card\", \"phone\", \"email\"]",
                    "categories = [\"secret\", \"email\"]",
                    "categories = [\"secret\"]\n[redaction.actions]\ncard = \"mask\"",
                    "categories = [\"secret\"]\n[redaction.actions]\ncard = \"redact\"\nphone = \"mask\"",
                    "categories = [\"secret\", \"phone\"]\n[redaction.actions]\ncard = \"reject\"",
                    "categories = [\"secret\"]\n[redaction.actions]\ncard = \"reject\"",
                    "categories = [\"secret\", \"email\"]\n[redaction.actions]\ncard = \"redact\"\nphone = \"reject\"",
                ],
            ),
            ("redaction.actions", &["card = \"mask\"", "card = \"redact\"", "card = \"reject\"", "phone = \"mask\"\nemail = \"reject\"", "ssn = \"mask\"\niban = \"redact\""]),
            ("recall", &["denied_labels = [\"hr\"]", "denied_labels = [\"legal\"]", "denied_labels = [\"hr\", \"legal\"]", "audit_reads = true", "audit_reads = false"]),
            ("types.semantic", &["gate = \"full\"", "gate = \"explicit\"", "gate = \"confirmation\"", "gate = \"approval\""]),
            ("types.episodic", &["gate = \"source\"", "gate = \"full\"", "gate = \"confirmation\""]),
            ("types.preference", &["gate = \"explicit\"", "gate = \"confirmation\""]),
            ("types.semantic.access", &["agent_private = true", "agent_private = false", "approver = \"admin\"", "approver = \"reviewer\""]),
            ("types.taxonomic.access", &["approver = \"admin\"", "agent_private = true"]),
        ];
        let one: Vec<(usize, String)> = settings.iter().enumerate().flat_map(|(i, (section, values))| values.iter().map(move |v| (i, format!("[{section}]\n{v}")))).collect();
        // An upper layer sets nothing or one setting; a lower layer one setting, or two of
        // different sections (a share of all such twos): a layer's value is compared where
        // another setting of the layer above implies it (a category's action).
        let mut alone: Vec<String> = vec![String::new()];
        alone.extend(one.iter().map(|(_, b)| b.clone()));
        let mut twos = alone[1..].to_vec();
        let stride = 17;
        for (n, (i, a)) in one.iter().enumerate() {
            twos.extend(one.iter().skip(n % stride).step_by(stride).filter(|(j, _)| j > i).map(|(_, b)| format!("{a}\n{b}")));
        }
        let specs = |scope: &str, bodies: &[String]| -> Vec<LayerSpec> {
            bodies
                .iter()
                .filter_map(|b| LayerSpec::parse(&format!("name = \"t\"\n[scope]\ntenant = \"acme\"\n{scope}\n{b}")).ok())
                .filter(|s| compile(s, &cfg, "acme", None).is_ok())
                .collect()
        };
        let (orgs, teams, agents) = (specs("", &alone), specs(TEAM, &twos), specs(AGENT, &alone[1..]));
        assert!(orgs.len() > 40 && teams.len() > 70 && agents.len() > 40, "the table compiles: {} org, {} team and {} agent specs", orgs.len(), teams.len(), agents.len());
        let mut merges = 0;
        // Finding 4907425666: how often a team's category list was accepted although it
        // lists fewer than the tenant's (an action turns the others on), and how often a
        // list was held to be looser.
        let (mut by_action, mut list_looser) = (0, 0);
        for (o, org) in orgs.iter().enumerate() {
            let org = (o > 0).then_some((org, Some(1)));
            let base = effective(&cfg, "acme", org, &[]).policy.policy;
            for (t, team) in teams.iter().enumerate() {
                // Both modes over the table, turn by turn: under review and already active.
                for mode in [if (o + t) % 2 == 0 { Mode::Candidate } else { Mode::Active }] {
                    let over = [link("team:support", team, mode)];
                    let eff = effective(&cfg, "acme", org, &over);
                    // The category list is held to be looser exactly when the layer leaves a
                    // category of the tenant's list off: neither listed nor given an action.
                    let (above, below) = (org.map(|o| spec_fields(o.0)).unwrap_or_default(), spec_fields(team));
                    if let (Some(upper), Some(lower)) = (above.get("redaction.categories"), below.get("redaction.categories")) {
                        let on = items(&categories_on(lower, below.keys()));
                        let off = items(upper).iter().any(|c| !on.contains(c));
                        let held = eff.conflicts.iter().any(|c| c.path == "redaction.categories" && matches!(c.rule, ConflictRule::Refused | ConflictRule::Overridden));
                        assert_eq!(held, off, "org {above:?}\nteam {below:?} ({mode:?}): {:?}", eff.conflicts);
                        by_action += usize::from(!off && items(upper).iter().any(|c| !items(lower).contains(c)));
                        list_looser += usize::from(off);
                    }
                    let merged = eff.policy.policy;
                    assert_eq!(weaker(&base, &merged), Vec::<String>::new(), "org {:?}\nteam {:?} ({mode:?})", org.map(|o| spec_fields(o.0)), spec_fields(team));
                    merges += 1;
                    // An agent under the team, for a share of the table (every combination
                    // of three would be a few hundred thousand merges).
                    for agent in agents.iter().skip((o + t) % 29).step_by(29).filter(|_| t % 3 == 0) {
                        let both = [link("team:support", team, Mode::Active), link("agent:agent:bot", agent, mode)];
                        let under = effective(&cfg, "acme", org, &both).policy.policy;
                        let above = effective(&cfg, "acme", org, &[link("team:support", team, Mode::Active)]).policy.policy;
                        assert_eq!(
                            weaker(&above, &under),
                            Vec::<String>::new(),
                            "org {:?}\nteam {:?}\nagent {:?} ({mode:?})",
                            org.map(|o| spec_fields(o.0)),
                            spec_fields(team),
                            spec_fields(agent)
                        );
                        merges += 1;
                    }
                }
            }
        }
        assert!(merges > 4_000, "{merges} merges");
        assert!(by_action > 0 && list_looser > 0, "{by_action} lists completed by an action, {list_looser} looser lists");
        // The comparison itself sees a loosening where there is one.
        let loose = compile(&spec("", "[redaction.actions]\ncard = \"mask\""), &cfg, "acme", None).unwrap().policy;
        let tight = compile(&spec("", "[redaction]\ncategories = [\"secret\", \"card\"]\n[write_gate]\nmax_content_chars = 100"), &cfg, "acme", None).unwrap().policy;
        assert_eq!(weaker(&tight, &loose), vec!["write_gate.max_content_chars", "redaction.card"]);
        assert!(weaker(&loose, &tight).is_empty());
    }

    /// Finding 4906373793: the report has every pair of layers that set a field differently,
    /// the org layer and the agent's too when the team is between them; what compiles is the
    /// running winner, as before. Finding 4906900977: every pair's `winner` and `effective`
    /// are those of the policy merged for the caller, so each layer's stack reports its own.
    #[test]
    fn every_pair_of_layers_that_differ_is_reported() {
        let cfg = Config::default();
        let org = spec("", "[ranking]\nrecency_weight = 0.1\ndefault_k = 8\n[write_gate]\nmax_content_chars = 4000");
        let team = spec(TEAM, "[ranking]\nrecency_weight = 0.2\ndefault_k = 12\n[write_gate]\nmax_content_chars = 3000");
        let agent = spec(AGENT, "[ranking]\nrecency_weight = 0.3\ndefault_k = 4\n[write_gate]\nmax_content_chars = 3500");
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &team, Mode::Active), link("agent:agent:bot", &agent, Mode::Active)]);
        assert_eq!((e.policy.policy.ranking.recency_weight, e.policy.policy.ranking.default_k, e.policy.policy.write_gate.max_content_chars), (0.3, 4, 3000));
        let all = |e: &Effective| -> Vec<(String, String, String, ConflictRule, String, Value)> {
            let mut v: Vec<_> = e.conflicts.iter().map(|c| (c.path.clone(), c.upper.clone(), c.lower.clone(), c.rule, c.winner.clone(), c.effective.clone())).collect();
            v.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
            v
        };
        let row = |path: &str, upper: &str, lower: &str, rule, winner: &str, effective: Value| {
            (path.to_string(), upper.to_string(), lower.to_string(), rule, winner.to_string(), effective)
        };
        let (bot, support) = ("agent:agent:bot", "team:support");
        // Three pairs a field, each with the rule between its two layers; the winner and the
        // value are the agent's stack's in every one of them, the org and team pair included.
        assert_eq!(
            all(&e),
            vec![
                row("ranking.default_k", "org", bot, ConflictRule::MostSpecific, bot, json!(4)),
                row("ranking.default_k", "org", support, ConflictRule::MostSpecific, bot, json!(4)),
                row("ranking.default_k", support, bot, ConflictRule::MostSpecific, bot, json!(4)),
                row("ranking.recency_weight", "org", bot, ConflictRule::MostSpecific, bot, json!(0.3)),
                row("ranking.recency_weight", "org", support, ConflictRule::MostSpecific, bot, json!(0.3)),
                row("ranking.recency_weight", support, bot, ConflictRule::MostSpecific, bot, json!(0.3)),
                // The agent is stricter than the tenant, and the team stricter than both.
                row("write_gate.max_content_chars", "org", bot, ConflictRule::Strictest, support, json!(3000)),
                row("write_gate.max_content_chars", "org", support, ConflictRule::Strictest, support, json!(3000)),
                row("write_gate.max_content_chars", support, bot, ConflictRule::Overridden, support, json!(3000)),
            ]
        );
        assert!(e.conflicts.iter().all(|c| c.upper_value != c.lower_value && !c.reason.is_empty() && !c.potential));
        // The pair's own values and rule are the pair's; where another layer's value runs,
        // the reason says so.
        let org_team = e.conflicts.iter().find(|c| c.path == "ranking.default_k" && c.upper == "org" && c.lower == support).unwrap();
        assert_eq!((&org_team.upper_value, &org_team.lower_value), (&json!(8), &json!(12)));
        assert!(org_team.reason.ends_with("the agent:agent:bot layer's value runs"), "{}", org_team.reason);
        // The same pair for a caller under the team's layer only: the team's value runs.
        let t = effective(&cfg, "acme", Some((&org, Some(1))), &[link(support, &team, Mode::Active)]);
        assert!(all(&t).contains(&row("ranking.default_k", "org", support, ConflictRule::MostSpecific, support, json!(12))), "{:?}", all(&t));
        // Two layers that agree are no pair, whatever the third sets.
        let same = spec(AGENT, "[ranking]\nrecency_weight = 0.1");
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link(support, &team, Mode::Active), link(bot, &same, Mode::Active)]);
        let of_bot: Vec<_> = e.conflicts.iter().filter(|c| c.lower == bot).map(|c| c.upper.as_str()).collect();
        assert_eq!(of_bot, vec![support], "{:?}", e.conflicts);
    }

    /// Finding 4906900962: a pair is of the two layers' declared values, not of the running
    /// value above the lower one. The tenant and an agent that deny the same label do not
    /// conflict because a team between them denies another; the union is what runs.
    #[test]
    fn a_pair_compares_what_the_two_layers_declare() {
        let cfg = Config::default();
        let org = spec("", "[recall]\ndenied_labels = [\"hr\"]");
        let team = spec(TEAM, "[recall]\ndenied_labels = [\"hr\", \"legal\"]");
        let agent = spec(AGENT, "[recall]\ndenied_labels = [\"hr\"]");
        let (bot, support) = ("agent:agent:bot", "team:support");
        let pairs =
            |e: &Effective| -> Vec<(String, String, ConflictRule, Value)> { e.conflicts.iter().map(|c| (c.upper.clone(), c.lower.clone(), c.rule, c.effective.clone())).collect() };
        // Without the team: the two agree, and nothing is reported.
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link(bot, &agent, Mode::Active)]);
        assert!(e.conflicts.is_empty(), "{:?}", e.conflicts);
        // With it: the agent is looser than the team, not than the tenant. The enforced
        // list is the union, and it is the `effective` of both pairs.
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link(support, &team, Mode::Active), link(bot, &agent, Mode::Active)]);
        assert_eq!(e.policy.policy.recall.denied_labels, vec!["hr".to_string(), "legal".to_string()]);
        assert_eq!(
            pairs(&e),
            vec![
                ("org".to_string(), support.to_string(), ConflictRule::Strictest, json!(["hr", "legal"])),
                (support.to_string(), bot.to_string(), ConflictRule::Overridden, json!(["hr", "legal"])),
            ]
        );
        // As a candidate the agent's spec is refused, and the refusal names the team.
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link(support, &team, Mode::Active), link(bot, &agent, Mode::Candidate)]);
        assert_eq!(
            pairs(&e),
            vec![
                ("org".to_string(), support.to_string(), ConflictRule::Strictest, json!(["hr", "legal"])),
                (support.to_string(), bot.to_string(), ConflictRule::Refused, json!(["hr", "legal"]))
            ]
        );
        // A loosening no declared value shows alone is still reported, against the layer the
        // running value is from: the team's list is overridden by the tenant's (it does not
        // repeat it), the union runs, and an agent that repeats only the team's is looser
        // than the union.
        let apart = spec(TEAM, "[recall]\ndenied_labels = [\"legal\"]");
        let agent = spec(AGENT, "[recall]\ndenied_labels = [\"legal\", \"x\"]");
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link(support, &apart, Mode::Active), link(bot, &agent, Mode::Candidate)]);
        assert_eq!(e.policy.policy.recall.denied_labels, vec!["hr".to_string(), "legal".to_string(), "x".to_string()]);
        let refused: Vec<_> = e.conflicts.iter().filter(|c| c.rule == ConflictRule::Refused).map(|c| (c.upper.as_str(), &c.upper_value, c.lower.as_str())).collect();
        // The tenant's value in the entry is the list the tenant declared, not the union.
        assert_eq!(refused, vec![("org", &json!(["hr"]), bot)], "{:?}", e.conflicts);
    }

    /// Finding 4907425671: a refusal that no pair of declared values shows is an entry of
    /// its own, against the value that runs above the layer and named as that (`combined`),
    /// with that value; no declared pair is dropped or rewritten for it. (Between specs
    /// that compile, a loosening of the running value is also one of some layer's declared
    /// value, so the stack is put into that state by hand here.)
    #[test]
    fn a_refusal_against_the_running_value_is_its_own_entry() {
        let path = "recall.denied_labels".to_string();
        let (bot, support) = ("agent:agent:bot", "team:support");
        for (mode, rule) in [(Mode::Candidate, ConflictRule::Refused), (Mode::Active, ConflictRule::Overridden)] {
            let mut stack = Stack::default();
            // What runs above the agent is the union of two layers; of the two declarations,
            // one is the agent's own list and the other is one the agent extends.
            stack.fields.insert(path.clone(), (json!(["hr", "legal"]), "org".into()));
            stack.set.insert(path.clone(), vec![("org".into(), json!(["hr"])), (support.into(), json!(["hr", "x"]))]);
            let agent: BTreeMap<String, Value> = [(path.clone(), json!(["hr", "x"]))].into();
            let found = stack.apply(bot, &agent, mode, false, true);
            let rows: Vec<_> = found.iter().map(|c| (c.upper.as_str(), &c.upper_value, c.lower.as_str(), c.rule)).collect();
            assert_eq!(
                rows,
                vec![
                    // The declared pair, as declared: the agent extends the tenant's list.
                    ("org", &json!(["hr"]), bot, ConflictRule::Strictest),
                    // The decision, against what runs: the union, which no layer declared.
                    (COMBINED, &json!(["hr", "legal"]), bot, rule),
                ],
                "{mode:?}"
            );
            assert!(found[1].reason.contains("the layers above it combine into"), "{}", found[1].reason);
            // The union runs on, with the agent's addition.
            assert_eq!(stack.fields[&path], (json!(["hr", "legal", "x"]), "org".to_string()));
        }
    }

    /// Finding 4907425666: a redaction category a layer turns on by giving it an action is
    /// on, whether or not the layer's list names it. A team that lists fewer categories than
    /// the tenant and gives the missing one an action loosens nothing and is accepted; the
    /// same list without the action is refused as before.
    #[test]
    fn a_category_enabled_by_an_action_counts_as_listed() {
        let mut cfg = Config::default();
        cfg.governance.redact = vec!["secret".into()];
        let org = spec("", "[redaction]\ncategories = [\"secret\", \"card\"]");
        let by_action = spec(TEAM, "[redaction]\ncategories = [\"secret\"]\n[redaction.actions]\ncard = \"reject\"");
        let dropped = spec(TEAM, "[redaction]\ncategories = [\"secret\"]");
        for mode in [Mode::Candidate, Mode::Active] {
            let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &by_action, mode)]);
            assert!(e.problems.is_empty());
            assert!(e.conflicts.iter().all(|c| !matches!(c.rule, ConflictRule::Refused | ConflictRule::Overridden)), "{mode:?}: {:?}", e.conflicts);
            // The two lists turn the same categories on: no pair on the list itself.
            assert!(e.conflicts.iter().all(|c| c.path != "redaction.categories"), "{:?}", e.conflicts);
            assert_eq!(e.policy.policy.redaction.rules(), vec!["secret", "card:reject"]);
        }
        for (mode, rule) in [(Mode::Candidate, ConflictRule::Refused), (Mode::Active, ConflictRule::Overridden)] {
            let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &dropped, mode)]);
            let c = rule_of(&e.conflicts, "redaction.categories");
            // Reported with the lists as the two layers declared them.
            assert_eq!((c.rule, c.upper.as_str(), &c.upper_value, &c.lower_value), (rule, "org", &json!(["secret", "card"]), &json!(["secret"])), "{mode:?}");
            assert_eq!(e.policy.policy.redaction.rules(), vec!["secret", "card"], "the card stays redacted");
        }
        // An action weaker than the one the tenant's list implies is still refused, on the
        // action: the list is not what loosens.
        let masked = spec(TEAM, "[redaction]\ncategories = [\"secret\"]\n[redaction.actions]\ncard = \"mask\"");
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &masked, Mode::Candidate)]);
        let refused: Vec<&str> = e.conflicts.iter().filter(|c| c.rule == ConflictRule::Refused).map(|c| c.path.as_str()).collect();
        assert_eq!(refused, vec!["redaction.actions.card"], "{:?}", e.conflicts);
        assert_eq!(e.policy.policy.redaction.rules(), vec!["secret", "card"]);
        // A team that adds a category by an action, and lists the tenant's, tightens: the
        // pair is reported with the team's list as written.
        let more = spec(TEAM, "[redaction]\ncategories = [\"secret\", \"card\"]\n[redaction.actions]\nphone = \"mask\"");
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &more, Mode::Candidate)]);
        assert!(e.conflicts.iter().all(|c| c.rule != ConflictRule::Refused), "{:?}", e.conflicts);
        assert_eq!(e.policy.policy.redaction.rules(), vec!["secret", "card", "phone:mask"]);
    }

    #[test]
    fn spec_fields_are_what_the_spec_sets() {
        let s = spec(TEAM, "[redaction.actions]\ncard = \"reject\"\n[types.semantic.access]\nagent_private = true\n[memory_types]\nallowed = [\"semantic\"]\n[types.preference]");
        let f = spec_fields(&s);
        assert_eq!(f.keys().map(String::as_str).collect::<Vec<_>>(), vec!["memory_types.allowed", "redaction.actions.card", "types.semantic.access.agent_private"]);
        let mut stack = Stack::default();
        stack.apply("team:support", &f, Mode::Active, false, true);
        let back = LayerSpec { team: None, agent: None, spec: stack.spec("acme").unwrap() };
        assert_eq!(spec_fields(&back), f);
        assert_eq!(class("types.semantic.access.partition"), Class::Tuning);
        assert_eq!(class("retention.scopes"), Class::OrgOnly);
        assert_eq!(class("language.enabled"), Class::Narrow);
    }
}

// SPDX-License-Identifier: Apache-2.0
//! Layered policies (G24, POL-06): the tenant's policy (the org layer), a layer per team and a
//! layer per agent, merged for each caller, with every conflict between layers found when a
//! layer is compiled and reported with the rule that decides it.
//!
//! **Who is in which layer.** A team is the `team` attribute of a principal, an agent is a
//! principal id. A principal has one team, so a caller is under at most three layers: org, its
//! team's, its own. Two team layers never meet in one request.
//!
//! **Merging** works on what the specs set, field by field, from the org layer down:
//! - a governance field takes the strictest value ([`Class`]); a lower layer that would loosen
//!   what a layer above it set never wins (PR-1, the rule `compile` holds against governance);
//! - a tuning field takes the value of the most specific layer that sets it (agent, team, org);
//! - retention is the org layer's alone (`compile` refuses it in a team or agent spec).
//!
//! The merged fields are then compiled as one spec, so the governance floor and every range
//! check hold for the result exactly as for a single policy.
//!
//! **Conflicts.** Where two layers declare one field differently, the merge records the pair:
//! both declared values, the rule between the two, and the layer whose value runs for the
//! caller the layers were merged for. For the layer being validated, proposed or approved, an
//! attempt to loosen what runs above it is `refused` (a violation); for a layer that is
//! already active under a layer that changes, it is `overridden` (reported with the upper
//! layer's proposal, and its approval needs the approver's word).
//!
//! **What a check depends on.** A command's check reads the active layers once and holds its
//! commit to them, each by its last activation. Who is in which team is not part of that
//! read where it can be avoided: the tenant's policy is compared with every lower layer
//! directly, a team's with every agent's layer (an override for an agent outside the team is
//! `potential`). Only a command in an agent's own layer depends on the agent's team, which
//! its commit reads again ([`LayerCheck::member`]).
//!
//! **At run time** a caller's merged policy is cached per (team, agent) next to the tenant's
//! active layers, which are read again every [`REFRESH`] and at once after an activation in the
//! tenant. A tenant without team or agent layers runs exactly the policy it ran before.

use super::*;

/// One layer of a tenant's policy.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Layer {
    /// The tenant-wide policy.
    Org,
    /// The layer of the principals whose `team` is this.
    Team(String),
    /// The layer of the principal with this id.
    Agent(String),
}

impl Layer {
    /// The layer a spec is for. A spec naming both is refused by the compiler.
    pub fn of(scope: &SpecScope) -> Layer {
        match (&scope.team, &scope.agent) {
            (_, Some(a)) => Layer::Agent(a.clone()),
            (Some(t), None) => Layer::Team(t.clone()),
            (None, None) => Layer::Org,
        }
    }

    /// From `--team` and `--agent` (or the same query parameters or body fields): at most one
    /// of them, and the tenant-wide policy only when neither is given. One that is given and
    /// empty is refused, never read as "neither": a rollback meant for a team would otherwise
    /// act on the tenant's policy.
    pub fn new(team: Option<&str>, agent: Option<&str>) -> anyhow::Result<Layer> {
        match (selector("team", team)?, selector("agent", agent)?) {
            (Some(_), Some(_)) => Err(error::invalid("name a team or an agent, not both: a policy layer is for one of them")),
            (Some(t), None) => Ok(Layer::Team(t.to_string())),
            (None, Some(a)) => Ok(Layer::Agent(a.to_string())),
            (None, None) => Ok(Layer::Org),
        }
    }

    /// As stored with an activation: empty for the org layer, so rows from before layers are
    /// the org layer's.
    pub fn key(&self) -> String {
        match self {
            Layer::Org => String::new(),
            l => l.label(),
        }
    }

    /// As shown: `org`, `team:<id>`, `agent:<id>`.
    pub fn label(&self) -> String {
        match self {
            Layer::Org => "org".into(),
            Layer::Team(t) => format!("team:{t}"),
            Layer::Agent(a) => format!("agent:{a}"),
        }
    }
}

/// A `team` or `agent` selector as a request gave it, trimmed; one that was given and is
/// empty is an invalid request.
pub(super) fn selector<'a>(what: &str, given: Option<&'a str>) -> anyhow::Result<Option<&'a str>> {
    match given.map(str::trim) {
        Some("") => Err(error::invalid(format!("`{what}` is empty: name the {what} whose policy layer is meant, or leave `{what}` out for the tenant's policy"))),
        named => Ok(named),
    }
}

/// The key of the layer a stored spec is for, from its `scope` ([`Layer::key`]): what a store
/// compares with the layer a version is approved or activated in.
pub fn layer_key_of(spec: &Value) -> String {
    let id = |k: &str| spec.get("scope").and_then(|s| s.get(k)).and_then(Value::as_str).map(str::to_string);
    match (id("team"), id("agent")) {
        (_, Some(a)) => Layer::Agent(a),
        (Some(t), None) => Layer::Team(t),
        (None, None) => Layer::Org,
    }
    .key()
}

/// The layer a stored spec is for (its `scope`).
pub(super) fn layer_of(rec: &PolicySpecRecord) -> Layer {
    let id = |k: &str| rec.spec.get("scope").and_then(|s| s.get(k)).and_then(Value::as_str).map(str::to_string);
    match (id("team"), id("agent")) {
        (_, Some(a)) => Layer::Agent(a),
        (Some(t), None) => Layer::Team(t),
        (None, None) => Layer::Org,
    }
}

/// A team or agent layer merged into a compiled policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyLayerRef")]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "PolicyConflictRule")]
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PolicyConflict {
    /// The spec field, e.g. `write_gate.max_content_chars` or `redaction.actions.card`.
    pub path: String,
    /// The layer above (`org`, `team:<id>`) and what it sets.
    pub upper: String,
    pub upper_value: Value,
    /// The layer below (`team:<id>`, `agent:<id>`) and what it sets.
    pub lower: String,
    pub lower_value: Value,
    pub rule: ConflictRule,
    /// The layer whose value decides.
    pub winner: String,
    /// What runs for a caller under both layers.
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

/// `GET /v1/policies/conflicts`: every conflict between the tenant's active layers.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PolicyConflictReport {
    pub tenant: String,
    /// In layer and path order.
    pub conflicts: Vec<PolicyConflict>,
    /// Layers that are active but not applied as written, and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// One setting of a merged policy and the layer it comes from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyEffectiveField")]
pub struct EffectiveField {
    /// A field of the compiled policy, e.g. `ranking.recency_weight`.
    pub path: String,
    pub value: Value,
    /// `config` (the configuration and its governance), `org`, `team:<id>` or `agent:<id>`.
    pub layer: String,
}

/// `GET /v1/policies/effective`: the policy a caller runs under, and where each setting is from.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PolicyLayerStatus")]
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
    /// Retention, how commitments are held and the org partition: the org layer's alone.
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
        "recall.org_subjects" => Class::OrgOnly,
        p if p.starts_with("types.") => match p.rsplit('.').next().unwrap_or_default() {
            "gate" => Class::Gate,
            "agent_private" => Class::On,
            "approver" => Class::Approver,
            "retention_days" | "ttl_secs" | "hold_until_fulfilled" | "default_due_days" | "manual_fulfilment" => Class::OrgOnly,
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
pub(super) fn looser(path: &str, from: &Value, to: &Value) -> bool {
    if from == to {
        return false;
    }
    match class(path) {
        Class::Tuning => false,
        Class::OrgOnly => match (from.as_u64(), to.as_u64()) {
            // Days, where 0 keeps for ever; a lifetime in seconds is not a governance setting.
            (Some(f), Some(t)) if path.ends_with("_days") => f > 0 && (t == 0 || t > f),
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

/// Whether the layer being merged is the one under review (a loosening is refused) or one
/// that is already active (a loosening is overridden).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Candidate,
    Active,
}

/// A value as JSON text reads it back: a weight written `0.3` is `0.3`, not the nearest
/// 32-bit float spelled out, so a report shows what the author wrote.
fn plain<T: Serialize>(v: &T) -> Value {
    serde_json::to_string(v).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// The fields a spec sets, by dotted path. Lists are one field; `redaction.actions` is one
/// field per category.
pub(super) fn spec_fields(spec: &PolicySpec) -> BTreeMap<String, Value> {
    let mut v = plain(spec);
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
                return on.then(|| plain(&body.redaction.actions.get(c).copied().unwrap_or(crate::config::RedactAction::Redact)));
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
            let Some((upper, from)) = self.fields.get(path).cloned() else {
                // No layer above set it. What runs there is still an upper value: one the
                // lower layer would loosen is kept, and the attempt is a conflict with the
                // layer that value is from.
                let over = floor(path).map(|(upper, from)| (compare(c, &upper, lower), upper, from));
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
            let running = compare(c, &upper, lower);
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
                let (rule, reason) = match compare(c, value, lower) {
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
            // the loosening (the running value combines several), it is reported against the
            // layer the running value is from, with that value.
            if loosens && !pairs.iter().any(|p| p.rule == loosening) {
                pairs.retain(|p| p.upper != from);
                pairs.push(pair(
                    &from,
                    &upper,
                    loosening,
                    format!("a governance setting: the {label} layer would loosen what runs above it (from the {from} layer), and a lower layer may only tighten (PR-1), {what}"),
                ));
            }
            found.extend(pairs);
        }
        found
    }

    /// Fill in each conflict's `winner` and `effective` from the merge as it ended: the layer
    /// whose value runs for the caller the layers were merged for, and that value. The pair's
    /// two values and its rule stay those of the pair.
    fn settle(&self, conflicts: &mut [PolicyConflict]) {
        for c in conflicts {
            let Some((value, from)) = self.fields.get(&c.path) else { continue };
            if *from != c.winner {
                c.reason.push_str(&format!("; of the layers merged for the caller, the {from} layer's value runs"));
            }
            c.winner = from.clone();
            c.effective = value.clone();
        }
    }

    /// The merged fields as one spec for the tenant, to be compiled like any other.
    fn spec(&self, tenant: &str) -> Result<PolicySpec, Vec<Violation>> {
        let bad = |m: String| vec![Violation { path: "layers".into(), rule: "format".into(), message: m }];
        let mut root = serde_json::Map::new();
        for (path, (v, _)) in &self.fields {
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
}

/// A team or agent layer to merge.
#[derive(Clone)]
pub(super) struct Link<'a> {
    pub label: String,
    pub spec: &'a PolicySpec,
    pub version: Option<u32>,
    pub mode: Mode,
}

/// A layer that was not merged as written.
pub(super) struct Problem {
    pub label: String,
    /// Only its tuning fields were left out; else the whole layer.
    pub tuning_only: bool,
    pub violations: Vec<Violation>,
}

impl Problem {
    fn text(&self) -> String {
        let why: Vec<String> = self.violations.iter().map(|v| v.to_string()).collect();
        let what = if self.tuning_only { "its tuning settings are not applied, its governance settings are" } else { "it is not applied" };
        format!("the {} layer does not compile over the layers above it, so {what}: {}", self.label, why.join("; "))
    }
}

/// The policy merged from the org spec and the layers under it.
pub(super) struct Effective {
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

/// Merge the org spec (absent: the configuration) and the given layers, top down, and compile
/// the result under governance. A layer that does not compile is left out, as an active org spec
/// that no longer compiles is: the rest still runs, and the problem is returned.
pub(super) fn effective(cfg: &Config, tenant: &str, org: Option<(&PolicySpec, Option<u32>)>, links: &[Link<'_>]) -> Effective {
    let mut base = default_policy(cfg, tenant);
    let (mut stack, mut origins, mut problems) = (Stack::default(), BTreeMap::new(), vec![]);
    if let Some((spec, version)) = org {
        match compile(spec, cfg, tenant, version) {
            Ok(c) => {
                stack.apply("org", &spec_fields(spec), Mode::Active, true, true);
                note_origins(&mut origins, &base.policy, &c.policy, "org");
                base = c;
            }
            Err(v) => problems.push(Problem { label: "org".into(), tuning_only: false, violations: v }),
        }
    }
    let mut current = base.policy.clone();
    let (mut refs, mut conflicts) = (vec![], vec![]);
    for l in links {
        if let Err(v) = compile(l.spec, cfg, tenant, l.version) {
            problems.push(Problem { label: l.label.clone(), tuning_only: false, violations: v });
            continue;
        }
        let fields = spec_fields(l.spec);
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
            let found = trial.apply_over(&l.label, &fields, l.mode, false, tuning, &floor);
            match trial.spec(tenant).and_then(|s| compile(&s, cfg, tenant, None)) {
                Ok(c) => {
                    merged = Some((trial, found, c));
                    break;
                }
                Err(v) => problems.push(Problem { label: l.label.clone(), tuning_only: tuning, violations: v }),
            }
        }
        let Some((trial, found, c)) = merged else { continue };
        note_origins(&mut origins, &current, &c.policy, &l.label);
        stack = trial;
        conflicts.extend(found);
        current = c.policy;
        refs.push(LayerRef { layer: l.label.clone(), name: l.spec.name.clone(), version: l.version, spec_hash: content_hash(&serde_json::to_string(l.spec).unwrap_or_default()) });
    }
    stack.settle(&mut conflicts);
    if refs.is_empty() {
        return Effective { policy: base, origins, conflicts, problems };
    }
    // The merged policy names the org spec it stands on and the layers over it.
    current.spec = base.policy.spec.clone();
    current.layers = refs;
    Effective { policy: CompiledPolicy::new(current), origins, conflicts, problems }
}

/// An active spec of a tenant, read.
pub(super) struct Active {
    layer: Layer,
    /// The id of the activation that made it the layer's active spec.
    activation: i64,
    rec: PolicySpecRecord,
    spec: PolicySpec,
}

/// The last activation of each active layer, by layer key, in key order: what a command
/// that read the layers holds its commit to (`PolicyCommit::if_layers`).
fn bases(active: &[Active]) -> Vec<(String, PolicyBase)> {
    let mut out: Vec<(String, PolicyBase)> = active.iter().map(|a| (a.layer.key(), PolicyBase { activation: a.activation, version: Some(a.rec.version) })).collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// A principal's team in its one form: trimmed, and none when nothing is left. Stored
/// values are compared in this form everywhere (the caller's policy, the reports, a layer's
/// key), so a team stored with spaces around it before the principal update trimmed it is
/// the same team to all of them.
pub fn team_id(team: Option<&str>) -> Option<&str> {
    team.map(str::trim).filter(|t| !t.is_empty())
}

impl Active {
    fn link(&self, mode: Mode) -> Link<'_> {
        Link { label: self.layer.label(), spec: &self.spec, version: Some(self.rec.version), mode }
    }
}

fn find<'a>(active: &'a [Active], layer: &Layer) -> Option<&'a Active> {
    active.iter().find(|a| a.layer == *layer)
}

/// What a caller in `team` with the id `agent` runs under, from the active layers.
fn chain(cfg: &Config, tenant: &str, active: &[Active], team: Option<&str>, agent: Option<&str>) -> Effective {
    let org = find(active, &Layer::Org).map(|a| (&a.spec, Some(a.rec.version)));
    let team = team.and_then(|t| find(active, &Layer::Team(t.to_string())));
    let agent = agent.and_then(|a| find(active, &Layer::Agent(a.to_string())));
    let links: Vec<Link<'_>> = team.into_iter().chain(agent).map(|a| a.link(Mode::Active)).collect();
    effective(cfg, tenant, org, &links)
}

/// A tenant's active layers and a candidate spec for one of them (POL-05): what a caller runs
/// under now, and what it would run under with the candidate active in its layer. Both are
/// merged by [`effective`], as the running policy is.
pub(super) struct Sides {
    active: Vec<Active>,
    layer: Layer,
    spec: PolicySpec,
}

impl Sides {
    /// Whether a caller in `team` with the id `agent` is under the candidate's layer.
    pub fn applies(&self, team: Option<&str>, agent: Option<&str>) -> bool {
        match &self.layer {
            Layer::Org => true,
            Layer::Team(t) => team == Some(t.as_str()),
            Layer::Agent(a) => agent == Some(a.as_str()),
        }
    }

    /// The team and agent a caller's policy is merged for: only those that have a layer, the
    /// candidate's included, so every caller under no layer shares one policy.
    pub fn key(&self, team: Option<&str>, agent: Option<&str>) -> (Option<String>, Option<String>) {
        let has = |l: Layer| l == self.layer || find(&self.active, &l).is_some();
        (team.filter(|t| has(Layer::Team(t.to_string()))).map(str::to_string), agent.filter(|a| has(Layer::Agent(a.to_string()))).map(str::to_string))
    }

    /// What the caller runs under now.
    pub fn current(&self, cfg: &Config, tenant: &str, team: Option<&str>, agent: Option<&str>) -> CompiledPolicy {
        chain(cfg, tenant, &self.active, team, agent).policy
    }

    /// What the caller would run under with the candidate active in its layer.
    pub fn candidate(&self, cfg: &Config, tenant: &str, team: Option<&str>, agent: Option<&str>) -> CompiledPolicy {
        let mine = |l: &Layer| (*l == self.layer).then(|| Link { label: l.label(), spec: &self.spec, version: None, mode: Mode::Active });
        let org = match &self.layer {
            Layer::Org => Some((&self.spec, None)),
            _ => find(&self.active, &Layer::Org).map(|a| (&a.spec, Some(a.rec.version))),
        };
        let link = |l: Layer| mine(&l).or_else(|| find(&self.active, &l).map(|a| a.link(Mode::Active)));
        let links: Vec<Link<'_>> = team.and_then(|t| link(Layer::Team(t.to_string()))).into_iter().chain(agent.and_then(|a| link(Layer::Agent(a.to_string())))).collect();
        effective(cfg, tenant, org, &links).policy
    }
}

fn dedup(conflicts: &mut Vec<PolicyConflict>) {
    let mut seen = std::collections::HashSet::new();
    conflicts.retain(|c| seen.insert((c.path.clone(), c.upper.clone(), c.lower.clone())));
    conflicts.sort_by(|a, b| (&a.lower, &a.upper, &a.path).cmp(&(&b.lower, &b.upper, &b.path)));
}

/// The layered part of an engine's policy cache: per tenant, the layers as last read, and how
/// many times the tenant's entry was invalidated.
#[derive(Default)]
pub(super) struct LayeredCache {
    tenants: HashMap<String, Layered>,
    /// Counts [`LayeredCache::invalidate`] per tenant. A read of the layers that started
    /// before an invalidation is not stored after it: it may be of the layers as they were
    /// before the activation the invalidation was for.
    generation: HashMap<String, u64>,
}

impl LayeredCache {
    pub(super) fn invalidate(&mut self, tenant: &str) {
        self.tenants.remove(tenant);
        *self.generation.entry(tenant.to_string()).or_default() += 1;
    }

    fn generation(&self, tenant: &str) -> u64 {
        self.generation.get(tenant).copied().unwrap_or(0)
    }
}

/// A tenant's active layers as an engine last read them, and what it merged from them.
pub(super) struct Layered {
    /// Layer and last activation of each active spec: what the merged policies were built from.
    sig: Vec<(String, PolicyBase)>,
    active: Arc<Vec<Active>>,
    /// The merged policy per (team, agent) that has a layer.
    effective: HashMap<(Option<String>, Option<String>), Arc<CompiledPolicy>>,
    /// The team of each caller seen since the layers were last read.
    teams: HashMap<String, Option<String>>,
    checked: Instant,
}

/// Callers remembered per tenant between two reads of its layers.
const MAX_CALLERS: usize = 4096;

/// What a layer's callers run under without the layer, with what was read to say so.
pub(super) struct Inherited {
    pub policy: CompiledPolicy,
    /// As [`LayerCheck::layers`].
    pub layers: Vec<(String, PolicyBase)>,
    /// As [`LayerCheck::member`].
    pub member: Option<(String, Option<String>)>,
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
    /// For an agent's layer: the agent's principal id and its team as the check read it
    /// ([`team_id`]; none: no team, or no stored principal). The team decides which layer
    /// is above the agent's, so the commit is held to it (`PolicyCommit::if_team`).
    pub member: Option<(String, Option<String>)>,
}

impl LayerCheck {
    /// A spec that does not compile on its own: nothing was read.
    pub(crate) fn failed(violations: Vec<Violation>) -> LayerCheck {
        LayerCheck { compiled: None, violations, conflicts: vec![], layers: vec![], running: None, member: None }
    }

    /// The team and agent layers of [`LayerCheck::layers`]: what an org-layer candidate's
    /// conflicts were found against (`TemplateCommit::if_layers`).
    pub(crate) fn under(&self) -> Vec<(String, PolicyBase)> {
        self.layers.iter().filter(|(key, _)| !key.is_empty()).cloned().collect()
    }

    /// The settings of lower layers the spec makes void for callers that are under both
    /// layers now: what an approval needs the approver's word for (POL-06). An entry marked
    /// `potential` is not one of them.
    pub(crate) fn overridden(&self) -> Vec<PolicyConflict> {
        self.conflicts.iter().filter(|c| c.rule == ConflictRule::Overridden && !c.potential).cloned().collect()
    }
}

impl Engine {
    /// A spec for the org layer compiled as `version` over the layers as they are active
    /// now, for a command that stores, approves and activates it in one transaction
    /// (a template package's policy, TPL-01): the compiled policy if it compiles, why not if
    /// it does not, what it sets differently from the layers under it, and the versions of
    /// those layers, all from one read ([`LayerCheck::under`] is the commit's condition).
    pub(crate) async fn policy_candidate(&self, tenant: &str, spec: &PolicySpec, version: u32) -> anyhow::Result<LayerCheck> {
        self.layer_check(tenant, spec, Some(version)).await
    }

    /// The last activation of each team and agent layer of a tenant that has a version
    /// active, by layer key, in key order, read now: the condition of a command whose policy
    /// is compared with no layer (a rollback to the default policy). A command that checks a
    /// candidate takes them from that check's own read ([`LayerCheck::under`]).
    pub(crate) async fn policy_layers_under(&self, tenant: &str) -> anyhow::Result<Vec<(String, PolicyBase)>> {
        Ok(bases(&self.layers_now(tenant).await?).into_iter().filter(|(key, _)| !key.is_empty()).collect())
    }

    /// The active spec of every layer of a tenant, read from the policy source now.
    async fn layers_now(&self, tenant: &str) -> anyhow::Result<Vec<Active>> {
        let mut out = vec![];
        for (activation, rec) in self.policy_source.active_layers_at(tenant).await? {
            match serde_json::from_value::<PolicySpec>(rec.spec.clone()) {
                Ok(spec) => out.push(Active { layer: Layer::of(&spec.scope), activation, rec, spec }),
                Err(e) => tracing::error!("tenant {tenant}: active policy v{} can't be read, so it is not applied: {e}", rec.version),
            }
        }
        Ok(out)
    }

    /// The spec active in one layer now, if the layer has one (POL-02: what a draft changes).
    pub(super) async fn layer_spec_now(&self, tenant: &str, layer: &Layer) -> anyhow::Result<Option<PolicySpec>> {
        Ok(self.layers_now(tenant).await?.into_iter().find(|a| a.layer == *layer).map(|a| a.spec))
    }

    /// The active layers, from this engine's cache while it is fresh. A read that an
    /// invalidation overtook (an activation in the tenant, by this engine, between the read
    /// and its return) is returned but not kept: the next request reads again.
    async fn layer_snapshot(&self, tenant: &str) -> anyhow::Result<Arc<Vec<Active>>> {
        let generation = {
            let m = self.policies.layered.lock().map_err(|_| anyhow::anyhow!("the policy cache is poisoned"))?;
            if let Some(a) = m.tenants.get(tenant).filter(|l| l.checked.elapsed() < REFRESH).map(|l| l.active.clone()) {
                return Ok(a);
            }
            m.generation(tenant)
        };
        let now = self.layers_now(tenant).await?;
        let sig = bases(&now);
        let mut m = self.policies.layered.lock().map_err(|_| anyhow::anyhow!("the policy cache is poisoned"))?;
        if m.generation(tenant) != generation {
            return Ok(Arc::new(now));
        }
        if let Some(l) = m.tenants.get_mut(tenant).filter(|l| l.sig == sig) {
            // Nothing was activated: the merged policies stand. A principal may have changed
            // teams, so who is in which team is read again.
            l.checked = Instant::now();
            l.teams.clear();
            return Ok(l.active.clone());
        }
        let active = Arc::new(now);
        m.tenants.insert(tenant.to_string(), Layered { sig, active: active.clone(), effective: HashMap::new(), teams: HashMap::new(), checked: Instant::now() });
        Ok(active)
    }

    /// The team of a principal of the tenant; none for a caller that is not a stored principal
    /// (the operator, an embedded engine's free-form actor). A lookup that fails is an error,
    /// never "no team": the caller would run without its team's restrictions.
    async fn principal_team(&self, tenant: &str, id: &str) -> anyhow::Result<Option<String>> {
        let p = self.store.principal_get(id).await.map_err(|e| e.context(format!("the team of {id} could not be read, so the policy it runs under is not known")))?;
        Ok(p.filter(|p| p.tenant == tenant).and_then(|p| team_id(p.team.as_deref()).map(str::to_string)))
    }

    /// [`Engine::principal_team`] for a caller, remembered between two reads of the layers.
    /// Only an answer is remembered: after a failed lookup the next request asks again.
    async fn caller_team(&self, tenant: &str, actor: &str) -> anyhow::Result<Option<String>> {
        if let Some(t) = self.policies.layered.lock().ok().and_then(|m| m.tenants.get(tenant).and_then(|l| l.teams.get(actor).cloned())) {
            return Ok(t);
        }
        let team = self.principal_team(tenant, actor).await?;
        if let Ok(mut m) = self.policies.layered.lock() {
            if let Some(l) = m.tenants.get_mut(tenant) {
                if l.teams.len() >= MAX_CALLERS {
                    l.teams.clear();
                }
                l.teams.insert(actor.to_string(), team.clone());
            }
        }
        Ok(team)
    }

    /// The policy an operation by `actor` runs under (POL-06): the tenant's policy with the
    /// layer of the actor's team and the actor's own layer merged over it. `actor` is the
    /// authenticated principal's id on every call through a [`crate::caller::Caller`]. A tenant
    /// without team or agent layers, and a caller under none of them, get the tenant's policy
    /// itself, as before layers. Nothing is read from the store while the cache is fresh. If
    /// the caller's team cannot be read, the call fails with the store's error (fail closed).
    pub async fn policy_for_actor(&self, tenant: &str, actor: Option<&str>) -> anyhow::Result<Arc<CompiledPolicy>> {
        let org = self.policy_for(tenant).await?;
        // A pinned engine (an evaluation replay) runs its one policy.
        let pinned = self.policy_pin.as_deref().is_some_and(|(t, _)| t == tenant);
        let Some(actor) = actor.filter(|_| !pinned) else { return Ok(org) };
        let active = self.layer_snapshot(tenant).await?;
        if active.iter().all(|a| a.layer == Layer::Org) {
            return Ok(org);
        }
        let agent = find(&active, &Layer::Agent(actor.to_string())).map(|_| actor.to_string());
        // Who is in which team is asked only where a team has a layer.
        let team = if active.iter().any(|a| matches!(a.layer, Layer::Team(_))) {
            self.caller_team(tenant, actor).await?.filter(|t| find(&active, &Layer::Team(t.clone())).is_some())
        } else {
            None
        };
        if agent.is_none() && team.is_none() {
            return Ok(org);
        }
        let key = (team, agent);
        if let Some(p) = self.policies.layered.lock().ok().and_then(|m| m.tenants.get(tenant).and_then(|l| l.effective.get(&key).cloned())) {
            return Ok(p);
        }
        let eff = chain(&self.cfg, tenant, &active, key.0.as_deref(), key.1.as_deref());
        for p in &eff.problems {
            tracing::error!("tenant {tenant}: {}", p.text());
        }
        // Recorded before any record can carry its version (GOV-03).
        self.store.policy_put(&eff.policy.line()).await?;
        let p = Arc::new(eff.policy);
        if let Ok(mut m) = self.policies.layered.lock() {
            // Kept only with the layers it was merged from.
            if let Some(l) = m.tenants.get_mut(tenant).filter(|l| Arc::ptr_eq(&l.active, &active)) {
                l.effective.insert(key, p.clone());
            }
        }
        Ok(p)
    }

    /// Compile a spec for its layer against the layers as they are active now (POL-06): what
    /// would run, the violations (a team or agent layer loosening a layer above it is one), and
    /// every conflict with a layer above or below it.
    pub(super) async fn layer_check(&self, tenant: &str, spec: &PolicySpec, version: Option<u32>) -> anyhow::Result<LayerCheck> {
        let layer = Layer::of(&spec.scope);
        let alone = match compile(spec, &self.cfg, tenant, version) {
            Ok(c) => c,
            Err(v) => return Ok(LayerCheck::failed(v)),
        };
        let cfg = &self.cfg;
        let active = self.layers_now(tenant).await?;
        let layers = bases(&active);
        let org = find(&active, &Layer::Org).map(|a| (&a.spec, Some(a.rec.version)));
        let me = Link { label: layer.label(), spec, version, mode: Mode::Candidate };
        let (mut conflicts, mut violations): (Vec<PolicyConflict>, Vec<Violation>) = (vec![], vec![]);
        let mut member = None;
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
                    conflicts.extend(effective(cfg, tenant, Some((spec, version)), &links).conflicts.into_iter().filter(|c| c.upper == "org" && c.lower == label));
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
                    let member = self.principal_team(tenant, id).await?.as_deref() == Some(t.as_str());
                    let label = a.layer.label();
                    let links = [Link { mode: Mode::Active, ..me.clone() }, a.link(Mode::Active)];
                    for mut c in effective(cfg, tenant, org, &links).conflicts.into_iter().filter(|c| c.upper == me.label && c.lower == label) {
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
                let team = self.principal_team(tenant, id).await?;
                member = Some((id.clone(), team.clone()));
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
            violations.push(Violation {
                path: c.path.clone(),
                rule: "PR-1".into(),
                message: format!(
                    "{} would loosen what the {} layer sets ({}); a team or agent layer may only make the layers above it stricter (PR-1, POL-06)",
                    c.lower_value, c.upper, c.upper_value
                ),
            });
        }
        let mut seen = std::collections::HashSet::new();
        violations.retain(|v| seen.insert((v.path.clone(), v.message.clone())));
        Ok(LayerCheck { compiled: Some(compiled), violations, conflicts, layers, running: Some(running), member })
    }

    /// The active layers, read now, with `spec` as the candidate of its layer (POL-05).
    pub(super) async fn layer_sides(&self, tenant: &str, spec: &PolicySpec) -> anyhow::Result<Sides> {
        Ok(Sides { active: self.layers_now(tenant).await?, layer: Layer::of(&spec.scope), spec: spec.clone() })
    }

    /// A team's or agent's spec compiled over the layers above it, or its violations as an error.
    pub(super) async fn layer_compiled(&self, tenant: &str, spec: &PolicySpec, version: Option<u32>) -> anyhow::Result<CompiledPolicy> {
        let check = self.layer_check(tenant, spec, version).await?;
        match check.compiled {
            Some(c) if check.violations.is_empty() => Ok(c),
            _ => Err(violations_error(&check.violations)),
        }
    }

    /// What a layer's callers run under while the layer itself has no policy, and the
    /// last activation of every layer as this read found them ([`LayerCheck::layers`]): a
    /// command that answers with the policy holds its commit to them.
    pub(super) async fn layer_without(&self, tenant: &str, layer: &Layer) -> anyhow::Result<Inherited> {
        let active = self.layers_now(tenant).await?;
        let (team, member) = match layer {
            Layer::Agent(id) => {
                let team = self.principal_team(tenant, id).await?;
                (team.clone(), Some((id.clone(), team)))
            }
            // A team's callers without its layer run the tenant's policy (and each its own
            // layer, which is not this layer's).
            _ => (None, None),
        };
        Ok(Inherited { policy: chain(&self.cfg, tenant, &active, team.as_deref(), None).policy, layers: bases(&active), member })
    }

    /// What a team's or agent's callers run under now, and a warning when the layer is not
    /// applied as written.
    pub(super) async fn layer_running(&self, tenant: &str, layer: &Layer) -> anyhow::Result<(CompiledPolicy, Option<String>)> {
        let active = self.layers_now(tenant).await?;
        let (team, agent) = match layer {
            Layer::Org => (None, None),
            Layer::Team(t) => (Some(t.clone()), None),
            Layer::Agent(id) => (self.principal_team(tenant, id).await?, Some(id.clone())),
        };
        let eff = chain(&self.cfg, tenant, &active, team.as_deref(), agent.as_deref());
        let label = layer.label();
        let mut warnings: Vec<String> = eff.problems.iter().filter(|p| p.label == label).map(Problem::text).collect();
        let mut overridden: Vec<&str> = eff.conflicts.iter().filter(|c| c.lower == label && c.rule == ConflictRule::Overridden).map(|c| c.path.as_str()).collect();
        overridden.dedup();
        if !overridden.is_empty() {
            warnings.push(format!(
                "a stricter layer above overrides {} of this layer ({}); see `memhouse policy conflicts`",
                plural(overridden.len(), "setting"),
                overridden.join(", ")
            ));
        }
        Ok((eff.policy, (!warnings.is_empty()).then(|| warnings.join("; "))))
    }

    /// The tenant's team and agent layers that have an active version, in label order.
    pub(super) async fn layer_statuses(&self, tenant: &str) -> anyhow::Result<Vec<LayerStatus>> {
        let active = self.layers_now(tenant).await?;
        let mut out = vec![];
        for a in active.iter().filter(|a| a.layer != Layer::Org) {
            let (team, agent) = match &a.layer {
                Layer::Agent(id) => (self.principal_team(tenant, id).await?, Some(id.clone())),
                Layer::Team(t) => (Some(t.clone()), None),
                Layer::Org => (None, None),
            };
            let eff = chain(&self.cfg, tenant, &active, team.as_deref(), agent.as_deref());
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
    pub async fn policy_conflicts(&self, tenant: &str, layer: Option<&Layer>) -> anyhow::Result<PolicyConflictReport> {
        let active = self.layers_now(tenant).await?;
        let (mut conflicts, mut warnings) = (vec![], vec![]);
        for a in active.iter().filter(|a| a.layer != Layer::Org) {
            let (team, agent) = match &a.layer {
                Layer::Agent(id) => (self.principal_team(tenant, id).await?, Some(id.clone())),
                Layer::Team(t) => (Some(t.clone()), None),
                Layer::Org => (None, None),
            };
            let eff = chain(&self.cfg, tenant, &active, team.as_deref(), agent.as_deref());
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
    pub async fn policy_effective(&self, tenant: &str, team: Option<&str>, agent: Option<&str>) -> anyhow::Result<PolicyEffective> {
        let (team, agent) = (selector("team", team)?, selector("agent", agent)?);
        self.policy_effective_of(tenant, team, agent).await
    }

    /// [`Engine::policy_effective`] for a team and an agent already in their one form.
    async fn policy_effective_of(&self, tenant: &str, team: Option<&str>, agent: Option<&str>) -> anyhow::Result<PolicyEffective> {
        let active = self.layers_now(tenant).await?;
        let eff = chain(&self.cfg, tenant, &active, team, agent);
        let mut body = plain(&eff.policy.policy);
        if let Some(o) = body.as_object_mut() {
            for k in ["tenant", "spec", "layers", "decisions"] {
                o.remove(k);
            }
        }
        let mut leaves = BTreeMap::new();
        flatten("", &body, &mut leaves);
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

    /// [`Engine::policy_effective`] for a principal: its team's layer and its own.
    pub async fn policy_effective_principal(&self, tenant: &str, id: &str) -> anyhow::Result<PolicyEffective> {
        let p = self.store.principal_get(id).await?.filter(|p| p.tenant == tenant).ok_or_else(|| error::not_found(format!("principal {id} not found")))?;
        // The stored team in the form the caller's own requests are resolved with
        // ([`team_id`]), not as a request's selector: the report is of what the principal runs
        // under.
        self.policy_effective_of(tenant, team_id(p.team.as_deref()), Some(id)).await
    }
}

fn plural(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(scope: &str, extra: &str) -> PolicySpec {
        parse_spec(&format!("name = \"t\"\n[scope]\ntenant = \"acme\"\n{scope}\n{extra}")).unwrap()
    }

    const TEAM: &str = "team = \"support\"";
    const AGENT: &str = "agent = \"agent:bot\"";

    fn link<'a>(label: &str, spec: &'a PolicySpec, mode: Mode) -> Link<'a> {
        Link { label: label.into(), spec, version: Some(2), mode }
    }

    fn rule_of<'a>(c: &'a [PolicyConflict], path: &str) -> &'a PolicyConflict {
        c.iter().find(|c| c.path == path).unwrap_or_else(|| panic!("no conflict on {path} in {c:?}"))
    }

    /// A spec says which layer it is for; one spec is for one layer, and retention is the org
    /// layer's alone.
    #[test]
    fn a_spec_names_its_layer() {
        let cfg = Config::default();
        assert_eq!(Layer::of(&spec("", "").scope), Layer::Org);
        assert_eq!(Layer::of(&spec(TEAM, "").scope), Layer::Team("support".into()));
        assert_eq!(Layer::of(&spec(AGENT, "").scope), Layer::Agent("agent:bot".into()));
        assert_eq!((Layer::Org.key(), Layer::Org.label()), (String::new(), "org".to_string()));
        assert_eq!(Layer::Team("support".into()).key(), "team:support");
        assert_eq!(Layer::Agent("agent:bot".into()).label(), "agent:agent:bot");
        assert!(Layer::new(Some("a"), Some("b")).is_err());
        assert_eq!(Layer::new(None, Some("agent:bot")).unwrap(), Layer::Agent("agent:bot".into()));
        // The org spec as it was serialises as it did: its hash, and so its version, stand.
        assert_eq!(serde_json::to_value(&spec("", "").scope).unwrap(), json!({ "tenant": "acme" }));
        let both = compile(&spec(&format!("{TEAM}\n{AGENT}"), ""), &cfg, "acme", None).unwrap_err();
        assert!(both.iter().any(|v| v.path == "scope" && v.rule == "scope"), "{both:?}");
        assert!(compile(&spec("team = \"a b\"", ""), &cfg, "acme", None).unwrap_err().iter().any(|v| v.path == "scope.team"));
        for extra in ["[retention]\nepisodic_days = 7", "[retention]\nworking_ttl_secs = 60", "[types.semantic]\nretention_days = 30", "[types.working]\nttl_secs = 60"] {
            let v = compile(&spec(TEAM, extra), &cfg, "acme", None).unwrap_err();
            assert!(v.iter().any(|v| v.rule == "layer"), "{extra}: {v:?}");
            assert!(compile(&spec("", extra), &cfg, "acme", None).is_ok(), "{extra} is the org layer's to set");
        }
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
        cfg.governance.actions.insert("card".into(), crate::config::RedactAction::Mask);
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
            assert!(c.effective == c.lower_value && !c.reason.is_empty());
        }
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
        assert_eq!(e.policy.policy.layers.iter().map(|l| l.layer.as_str()).collect::<Vec<_>>(), vec!["team:support", "agent:agent:bot"]);
        // The merged policy differs from the tenant's and is its own version.
        assert!(e.policy.version.starts_with("layers-"));
        assert_ne!(e.policy.version, compile(&org, &cfg, "acme", Some(1)).unwrap().version);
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
        // Once the merge is settled, every entry says what the stack holds for its path, and
        // its winner is the layer that value is from.
        stack.settle(&mut all);
        for c in &all {
            let (value, from) = &stack.fields[&c.path];
            assert_eq!((value, from), (&c.effective, &c.winner), "{} between {} and {}", c.path, c.upper, c.lower);
        }
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &team, Mode::Active), link("agent:agent:bot", &agent, Mode::Active)]);
        assert_eq!(e.conflicts, all);
        let p = &e.policy.policy;
        assert_eq!((p.write_gate.max_content_chars, p.write_gate.admission, p.ranking.recency_weight), (3000, Admission::Review, 0.4));
        assert_eq!(rule_of(&all, "write_gate.admission").rule, ConflictRule::Overridden);
        let over = all.iter().find(|c| c.path == "write_gate.max_content_chars" && c.lower == "agent:agent:bot").unwrap();
        assert_eq!((over.rule, over.winner.as_str(), &over.effective), (ConflictRule::Overridden, "team:support", &json!(3000)));
    }

    /// Tuning settings that are valid each and invalid together leave the layer's governance
    /// settings applied; a layer that does not compile on its own is left out.
    #[test]
    fn a_layer_that_does_not_merge_still_tightens() {
        let cfg = Config::default();
        let org = spec("", "[ranking]\nkeyword_weight = 0");
        let team = spec(TEAM, "[ranking]\nvector_weight = 0\n[recall]\ndenied_labels = [\"legal\"]");
        let e = effective(&cfg, "acme", Some((&org, Some(1))), &[link("team:support", &team, Mode::Active)]);
        assert_eq!(e.problems.len(), 1);
        assert!(e.problems[0].tuning_only && e.problems[0].text().contains("team:support"));
        assert_eq!(e.policy.policy.recall.denied_labels, vec!["legal"]);
        assert_eq!((e.policy.policy.ranking.keyword_weight, e.policy.policy.ranking.vector_weight), (0.0, cfg.memory.vector_weight));
        // Governance tightened after the layer was approved: the layer no longer compiles.
        let mut strict = Config::default();
        strict.governance.denied_labels = vec!["hr".into()];
        let e = effective(&strict, "acme", None, &[link("team:support", &team, Mode::Active)]);
        assert!(e.problems.len() == 1 && !e.problems[0].tuning_only);
        assert_eq!(e.policy, default_policy(&strict, "acme"));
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
        use crate::config::RedactAction;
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
        for c in crate::gate::CATEGORIES {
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
        let specs = |scope: &str, bodies: &[String]| -> Vec<PolicySpec> {
            bodies
                .iter()
                .filter_map(|b| parse_spec(&format!("name = \"t\"\n[scope]\ntenant = \"acme\"\n{scope}\n{b}")).ok())
                .filter(|s| compile(s, &cfg, "acme", None).is_ok())
                .collect()
        };
        let (orgs, teams, agents) = (specs("", &alone), specs(TEAM, &twos), specs(AGENT, &alone[1..]));
        assert!(orgs.len() > 40 && teams.len() > 70 && agents.len() > 40, "the table compiles: {} org, {} team and {} agent specs", orgs.len(), teams.len(), agents.len());
        let mut merges = 0;
        for (o, org) in orgs.iter().enumerate() {
            let org = (o > 0).then_some((org, Some(1)));
            let base = effective(&cfg, "acme", org, &[]).policy.policy;
            for (t, team) in teams.iter().enumerate() {
                // Both modes over the table, turn by turn: under review and already active.
                for mode in [if (o + t) % 2 == 0 { Mode::Candidate } else { Mode::Active }] {
                    let over = [link("team:support", team, mode)];
                    let merged = effective(&cfg, "acme", org, &over).policy.policy;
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
        let refused: Vec<_> = e.conflicts.iter().filter(|c| c.rule == ConflictRule::Refused).map(|c| (c.upper.as_str(), c.lower.as_str())).collect();
        assert_eq!(refused, vec![("org", bot)], "{:?}", e.conflicts);
    }

    /// Finding 4906373787: a selector that was given and is empty is refused, never read as
    /// the tenant's policy.
    #[test]
    fn an_empty_selector_is_refused() {
        for (team, agent) in [(Some(""), None), (Some("  "), None), (None, Some("")), (None, Some("\t")), (Some("support"), Some(" ")), (Some(""), Some(""))] {
            let e = Layer::new(team, agent).unwrap_err();
            assert_eq!(error::coded(&e), Some(error::ErrorCode::InvalidRequest), "{team:?} {agent:?}");
            assert!(e.to_string().contains("is empty"), "{e}");
        }
        assert_eq!(Layer::new(None, None).unwrap(), Layer::Org);
        assert_eq!(Layer::new(Some(" support "), None).unwrap(), Layer::Team("support".into()));
        assert_eq!(layer_key_of(&json!({ "scope": { "tenant": "acme", "team": "support" } })), "team:support");
        assert_eq!(layer_key_of(&json!({ "scope": { "tenant": "acme", "agent": "agent:bot" } })), "agent:agent:bot");
        assert_eq!(layer_key_of(&json!({ "name": "x" })), "");
    }

    #[test]
    fn spec_fields_are_what_the_spec_sets() {
        let s = spec(TEAM, "[redaction.actions]\ncard = \"reject\"\n[types.semantic.access]\nagent_private = true\n[memory_types]\nallowed = [\"semantic\"]\n[types.preference]");
        let f = spec_fields(&s);
        assert_eq!(f.keys().map(String::as_str).collect::<Vec<_>>(), vec!["memory_types.allowed", "redaction.actions.card", "types.semantic.access.agent_private"]);
        let mut stack = Stack::default();
        stack.apply("team:support", &f, Mode::Active, false, true);
        let back = stack.spec("acme").unwrap();
        assert_eq!(spec_fields(&back), f);
        assert_eq!(Layer::of(&back.scope), Layer::Org);
        assert_eq!(class("types.semantic.access.partition"), Class::Tuning);
        assert_eq!(class("retention.scopes"), Class::OrgOnly);
        assert_eq!(class("language.enabled"), Class::Narrow);
    }
}

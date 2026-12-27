// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! A policy spec and the layer it is for. The spec format is the open source one with two more
//! fields in `[scope]`: `team` or `agent`. With neither, the spec is the tenant-wide policy.

use memhouse_core::config::Config;
use memhouse_core::engine::content_hash;
use memhouse_core::error;
use memhouse_core::policy::{compile, CompiledPolicy, PolicySpec, Violation};
use memhouse_core::types::MemoryKind;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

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

    /// The layer a stored spec is for, by the derivation a store holds a commit to.
    pub fn of_stored(spec: &Value) -> Layer {
        Layer::from_key(&memhouse_core::policy::layer_key_of(spec))
    }

    fn from_key(key: &str) -> Layer {
        match key.split_once(':') {
            Some(("team", t)) => Layer::Team(t.to_string()),
            Some(("agent", a)) => Layer::Agent(a.to_string()),
            _ => Layer::Org,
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
pub(crate) fn selector<'a>(what: &str, given: Option<&'a str>) -> anyhow::Result<Option<&'a str>> {
    match given.map(str::trim) {
        Some("") => Err(error::invalid(format!("`{what}` is empty: name the {what} whose policy layer is meant, or leave `{what}` out for the tenant's policy"))),
        named => Ok(named),
    }
}

/// A policy spec with the layer it is for. As JSON it is one document, the spec with `team` and
/// `agent` in its `scope`: that is what is stored, and what the layer's key is derived from.
#[derive(Debug, Clone, PartialEq)]
pub struct LayerSpec {
    pub team: Option<String>,
    pub agent: Option<String>,
    /// The settings, and the tenant.
    pub spec: PolicySpec,
}

impl Serialize for LayerSpec {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut v = serde_json::to_value(&self.spec).map_err(serde::ser::Error::custom)?;
        if let Some(scope) = v.get_mut("scope").and_then(Value::as_object_mut) {
            for (k, id) in [("team", &self.team), ("agent", &self.agent)] {
                if let Some(id) = id {
                    scope.insert(k.into(), id.clone().into());
                }
            }
        }
        v.serialize(s)
    }
}

impl<'de> Deserialize<'de> for LayerSpec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let mut v = Value::deserialize(d)?;
        let mut take = |k: &str| match v.get_mut("scope").and_then(Value::as_object_mut).and_then(|s| s.remove(k)) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(id)) => Ok(Some(id)),
            Some(_) => Err(D::Error::custom(format!("scope.{k} is not a string"))),
        };
        let (team, agent) = (take("team")?, take("agent")?);
        Ok(LayerSpec { team, agent, spec: serde_json::from_value(v).map_err(D::Error::custom)? })
    }
}

impl LayerSpec {
    /// Read a spec as TOML or JSON.
    pub fn parse(text: &str) -> anyhow::Result<LayerSpec> {
        let t = text.trim_start();
        let r: Result<LayerSpec, String> = if t.starts_with('{') { serde_json::from_str(t).map_err(|e| e.to_string()) } else { toml::from_str(t).map_err(|e| e.to_string()) };
        r.map_err(|e| error::invalid(format!("the policy spec can't be read: {}", e.trim())))
    }

    /// The layer the spec is for. One naming a team and an agent does not compile.
    pub fn layer(&self) -> Layer {
        match (&self.team, &self.agent) {
            (_, Some(a)) => Layer::Agent(a.clone()),
            (Some(t), None) => Layer::Team(t.clone()),
            (None, None) => Layer::Org,
        }
    }

    /// The same settings for `layer`: a spec that names no layer takes it, one that names another
    /// is not silently moved.
    pub fn in_layer(mut self, layer: &Layer) -> anyhow::Result<LayerSpec> {
        let own = self.layer();
        match layer {
            Layer::Org => {}
            Layer::Team(t) if own == Layer::Org => self.team = Some(t.clone()),
            Layer::Agent(a) if own == Layer::Org => self.agent = Some(a.clone()),
            l if own == *l => {}
            l => return Err(error::invalid(format!("the spec is for the {} layer (its [scope]), not {}", own.label(), l.label()))),
        }
        Ok(self)
    }

    /// The hash the version is stored with.
    pub fn hash(&self) -> String {
        content_hash(&serde_json::to_value(self).unwrap_or_default().to_string())
    }

    /// Compile the spec on its own, under the configuration's governance: the open source compiler's
    /// checks, and what a team or agent layer may not set at all. What it sets is compared with
    /// the layers above it by [`crate::Layers`].
    pub fn compile(&self, cfg: &Config, tenant: &str, version: Option<u32>) -> Result<CompiledPolicy, Vec<Violation>> {
        let mut errs = vec![];
        let mut err = |path: &str, rule: &str, message: &str| errs.push(Violation { path: path.into(), rule: rule.into(), message: message.into() });
        if self.team.is_some() && self.agent.is_some() {
            err("scope", "scope", "names a team and an agent; a spec is for one layer: the tenant (neither), one team or one agent");
        }
        for (path, id) in [("scope.team", &self.team), ("scope.agent", &self.agent)] {
            if id.as_ref().is_some_and(|id| id.is_empty() || id.len() > 128 || id.chars().any(|c| c.is_control() || c.is_whitespace())) {
                err(path, "range", "an id is 1 to 128 characters without spaces");
            }
        }
        if self.layer() != Layer::Org {
            // Retention runs for the tenant, over records and their scopes, not for a caller: a
            // layer that set it would promise what the purge does not do.
            let by_scope = "retention is set in the tenant's policy; for one team's or agent's records use [[retention.scopes]] there";
            let r = self.spec.retention.as_ref();
            if r.is_some_and(|r| r.episodic_days.is_some() || r.working_ttl_secs.is_some() || !r.scopes.is_empty()) {
                err("retention", "layer", by_scope);
            }
            for kind in MemoryKind::ALL {
                let t = self.spec.types.as_ref().and_then(|t| t.of(kind));
                if t.is_some_and(|t| t.retention_days.is_some() || t.ttl_secs.is_some()) {
                    err(&format!("types.{}", kind.as_str()), "layer", by_scope);
                }
            }
            // The rest that is about the tenant's records and not about one caller: which subjects
            // are the organisation's, and that every commitment waits for its connector.
            if self.spec.recall.as_ref().is_some_and(|r| r.org_subjects.is_some()) {
                err("recall.org_subjects", "layer", "the organisation's subjects are named in the tenant's policy");
            }
            let c = self.spec.types.as_ref().and_then(|t| t.of(MemoryKind::Commitment));
            if c.is_some_and(|c| c.hold_until_fulfilled.is_some() || c.default_due_days.is_some() || c.manual_fulfilment.is_some()) {
                err("types.commitment.hold_until_fulfilled", "layer", "commitments are held, or not, for the whole tenant: set it in the tenant's policy");
            }
        }
        match compile(&self.spec, cfg, tenant, version) {
            Ok(c) if errs.is_empty() => Ok(c),
            Ok(_) => Err(errs),
            Err(v) => {
                errs.extend(v);
                Err(errs)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use memhouse_core::policy::layer_key_of;
    use serde_json::json;

    fn spec(scope: &str, extra: &str) -> LayerSpec {
        LayerSpec::parse(&format!("name = \"t\"\n[scope]\ntenant = \"acme\"\n{scope}\n{extra}")).unwrap()
    }

    const TEAM: &str = "team = \"support\"";
    const AGENT: &str = "agent = \"agent:bot\"";

    /// A spec for a layer compiled on its own.
    fn compile(s: &LayerSpec, cfg: &Config, tenant: &str, version: Option<u32>) -> Result<CompiledPolicy, Vec<Violation>> {
        s.compile(cfg, tenant, version)
    }

    /// A spec says which layer it is for; one spec is for one layer, and retention is the org
    /// layer's alone.
    #[test]
    fn a_spec_names_its_layer() {
        let cfg = Config::default();
        assert_eq!(spec("", "").layer(), Layer::Org);
        assert_eq!(spec(TEAM, "").layer(), Layer::Team("support".into()));
        assert_eq!(spec(AGENT, "").layer(), Layer::Agent("agent:bot".into()));
        assert_eq!((Layer::Org.key(), Layer::Org.label()), (String::new(), "org".to_string()));
        assert_eq!(Layer::Team("support".into()).key(), "team:support");
        assert_eq!(Layer::Agent("agent:bot".into()).label(), "agent:agent:bot");
        assert!(Layer::new(Some("a"), Some("b")).is_err());
        assert_eq!(Layer::new(None, Some("agent:bot")).unwrap(), Layer::Agent("agent:bot".into()));
        // The org spec as it was serialises as it did: its hash, and so its version, stand.
        assert_eq!(serde_json::to_value(spec("", "")).unwrap()["scope"], json!({ "tenant": "acme" }));
        let both = compile(&spec(&format!("{TEAM}\n{AGENT}"), ""), &cfg, "acme", None).unwrap_err();
        assert!(both.iter().any(|v| v.path == "scope" && v.rule == "scope"), "{both:?}");
        assert!(compile(&spec("team = \"a b\"", ""), &cfg, "acme", None).unwrap_err().iter().any(|v| v.path == "scope.team"));
        for extra in ["[retention]\nepisodic_days = 7", "[retention]\nworking_ttl_secs = 60", "[types.semantic]\nretention_days = 30", "[types.working]\nttl_secs = 60"] {
            let v = compile(&spec(TEAM, extra), &cfg, "acme", None).unwrap_err();
            assert!(v.iter().any(|v| v.rule == "layer"), "{extra}: {v:?}");
            assert!(compile(&spec("", extra), &cfg, "acme", None).is_ok(), "{extra} is the org layer's to set");
        }
        // As the guide of the open source policy has it: "in the tenant's policy only".
        for (extra, path) in
            [("[recall]\norg_subjects = [\"help\"]", "recall.org_subjects"), ("[types.commitment]\nhold_until_fulfilled = true", "types.commitment.hold_until_fulfilled")]
        {
            for scope in [TEAM, AGENT] {
                let v = compile(&spec(scope, extra), &cfg, "acme", None).unwrap_err();
                assert!(v.iter().any(|v| v.rule == "layer" && v.path == path), "{extra}: {v:?}");
            }
            assert!(compile(&spec("", extra), &cfg, "acme", None).is_ok(), "{extra} is the org layer's to set");
        }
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
}

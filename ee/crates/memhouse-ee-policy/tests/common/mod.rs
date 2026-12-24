// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! An engine with policy layers, and the layer commands on it.

use memhouse_core::policy::{CompiledPolicy, PolicyDiff, PolicyTarget};
use memhouse_core::Engine;
use memhouse_ee_policy::*;
use std::sync::Arc;

/// An engine with [`LayeredPolicies`]. It is the engine, so a test reads what a request would.
#[derive(Clone)]
pub struct Layered {
    pub engine: Engine,
    /// The engine's own merging component, for what only its cache shows.
    #[allow(dead_code)]
    pub policies: Arc<LayeredPolicies>,
}

impl std::ops::Deref for Layered {
    type Target = Engine;
    fn deref(&self) -> &Engine {
        &self.engine
    }
}

impl std::ops::DerefMut for Layered {
    fn deref_mut(&mut self) -> &mut Engine {
        &mut self.engine
    }
}

#[allow(dead_code)]
impl Layered {
    pub fn new(engine: Engine) -> Layered {
        let policies = Arc::new(LayeredPolicies::default());
        Layered { engine: engine.with_policy_layers(policies.clone()), policies }
    }

    pub fn layers(&self) -> Layers<'_> {
        Layers::of(&self.engine)
    }

    pub async fn validate(&self, tenant: &str, spec: &LayerSpec) -> anyhow::Result<LayerValidation> {
        self.layers().validate(tenant, spec).await
    }

    pub async fn propose(&self, tenant: &str, spec: &LayerSpec, by: &str) -> anyhow::Result<LayerVersion> {
        self.layers().propose(tenant, spec, by, None).await
    }

    pub async fn approve(&self, tenant: &str, version: u32, by: &str) -> anyhow::Result<CompiledPolicy> {
        self.layers().approve(tenant, version, by, false).await
    }

    pub async fn approve_accepting(&self, tenant: &str, version: u32, by: &str) -> anyhow::Result<CompiledPolicy> {
        self.layers().approve(tenant, version, by, true).await
    }

    pub async fn rollback(&self, tenant: &str, layer: &Layer, to: Option<PolicyTarget>, by: &str) -> anyhow::Result<CompiledPolicy> {
        self.layers().rollback(tenant, layer, to, by).await
    }

    pub async fn diff(&self, tenant: &str, req: &LayerDiffRequest) -> anyhow::Result<PolicyDiff> {
        self.layers().diff(tenant, req).await
    }

    /// A layer's status, flattened as the API answers it.
    pub async fn status(&self, tenant: &str, layer: &Layer) -> anyhow::Result<LayeredStatus> {
        self.layers().status(tenant, layer).await
    }

    pub async fn conflicts(&self, tenant: &str, layer: Option<&Layer>) -> anyhow::Result<PolicyConflictReport> {
        self.layers().conflicts(tenant, layer).await
    }

    pub async fn effective(&self, tenant: &str, team: Option<&str>, agent: Option<&str>) -> anyhow::Result<PolicyEffective> {
        self.layers().effective(tenant, team, agent).await
    }

    pub async fn effective_principal(&self, tenant: &str, id: &str) -> anyhow::Result<PolicyEffective> {
        self.layers().effective_principal(tenant, id).await
    }
}

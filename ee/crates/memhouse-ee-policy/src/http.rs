// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! The routes of policy layers, `/v1/policy-layers…`: served next to the open source API, behind
//! the same authentication, each operation authorized as the policy operation it is.

use crate::*;
use axum::extract::Json;
use axum::routing::{get, post};
use axum::Router;
use memhouse_core::access::{AccessRequest, Operation};
use memhouse_core::caller::Caller;
use memhouse_core::error;
use memhouse_core::policy::{CompiledPolicy, PolicyDiff, PolicyTarget};
use memhouse_server::{ApiResult, AppState, Body, PathParam, QueryParams, Who};
use serde::Deserialize;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/policy-layers", get(status).post(propose))
        .route("/v1/policy-layers/validate", post(validate))
        .route("/v1/policy-layers/diff", post(diff))
        .route("/v1/policy-layers/draft", post(draft))
        .route("/v1/policy-layers/dry-run", post(dry_run))
        .route("/v1/policy-layers/rollback", post(rollback))
        .route("/v1/policy-layers/conflicts", get(conflicts))
        .route("/v1/policy-layers/effective", get(effective))
        .route("/v1/policy-layers/{version}", get(version))
        .route("/v1/policy-layers/{version}/approve", post(approve))
}

/// The commands on the caller's engine, once the caller may do `op`.
async fn allowed(c: &Caller, op: Operation) -> anyhow::Result<Layers<'_>> {
    c.decide(&AccessRequest::new(op)).await?;
    Ok(Layers::of(&c.engine))
}

/// Which layer a call is about: neither is the tenant-wide policy.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LayerParams {
    team: Option<String>,
    agent: Option<String>,
}

impl LayerParams {
    fn layer(&self) -> anyhow::Result<Layer> {
        Layer::new(self.team.as_deref(), self.agent.as_deref())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpecBody {
    spec: LayerSpec,
    /// Why the change is proposed (kept with the version).
    note: Option<String>,
}

async fn status(Who(c): Who, QueryParams(p): QueryParams<LayerParams>) -> ApiResult<LayeredStatus> {
    Ok(Json(allowed(&c, Operation::PolicyRead).await?.status(c.tenant(), &p.layer()?).await?))
}

async fn version(Who(c): Who, PathParam(version): PathParam<u32>) -> ApiResult<LayerVersion> {
    Ok(Json(allowed(&c, Operation::PolicyRead).await?.version(c.tenant(), version).await?))
}

async fn propose(Who(c): Who, Body(req): Body<SpecBody>) -> ApiResult<LayerVersion> {
    Ok(Json(allowed(&c, Operation::PolicyPropose).await?.propose(c.tenant(), &req.spec, c.who.id(), req.note.as_deref()).await?))
}

async fn validate(Who(c): Who, Body(req): Body<SpecBody>) -> ApiResult<LayerValidation> {
    Ok(Json(allowed(&c, Operation::PolicyRead).await?.validate(c.tenant(), &req.spec).await?))
}

async fn dry_run(Who(c): Who, Body(req): Body<PolicyDryRunRequest>) -> ApiResult<PolicyDryRun> {
    Ok(Json(Layers::dry_run_for(&c, &req).await?))
}

async fn draft(Who(c): Who, Body(req): Body<PolicyDraftRequest>) -> ApiResult<PolicyDraft> {
    Ok(Json(Layers::draft_for(&c, &req).await?))
}

async fn diff(Who(c): Who, Body(req): Body<LayerDiffRequest>) -> ApiResult<PolicyDiff> {
    Ok(Json(allowed(&c, Operation::PolicyRead).await?.diff(c.tenant(), &req).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveParams {
    /// The approver accepts that the version overrides settings of lower layers.
    #[serde(default)]
    accept_conflicts: bool,
}

async fn approve(Who(c): Who, PathParam(version): PathParam<u32>, QueryParams(p): QueryParams<ApproveParams>) -> ApiResult<CompiledPolicy> {
    Ok(Json(allowed(&c, Operation::PolicyApprove).await?.approve(c.tenant(), version, c.who.id(), p.accept_conflicts).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RollbackBody {
    /// `default` (no policy of its own, for a layer) or an approved version; absent: the one
    /// active before the current one.
    to: Option<String>,
    team: Option<String>,
    agent: Option<String>,
}

async fn rollback(Who(c): Who, Body(req): Body<RollbackBody>) -> ApiResult<CompiledPolicy> {
    let layers = allowed(&c, Operation::PolicyApprove).await?;
    let to = req.to.as_deref().map(PolicyTarget::parse).transpose()?;
    let layer = Layer::new(req.team.as_deref(), req.agent.as_deref())?;
    Ok(Json(layers.rollback(c.tenant(), &layer, to, c.who.id()).await?))
}

async fn conflicts(Who(c): Who, QueryParams(p): QueryParams<LayerParams>) -> ApiResult<PolicyConflictReport> {
    let layers = allowed(&c, Operation::PolicyRead).await?;
    let layer = p.layer()?;
    Ok(Json(layers.conflicts(c.tenant(), Some(&layer).filter(|l| **l != Layer::Org)).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EffectiveParams {
    principal: Option<String>,
    team: Option<String>,
    agent: Option<String>,
}

async fn effective(Who(c): Who, QueryParams(p): QueryParams<EffectiveParams>) -> ApiResult<PolicyEffective> {
    let layers = allowed(&c, Operation::PolicyRead).await?;
    Ok(Json(match p.principal.as_deref() {
        Some(_) if p.team.is_some() || p.agent.is_some() => return Err(error::invalid("name a principal, or a team and an agent, not both").into()),
        Some(id) => layers.effective_principal(c.tenant(), id).await?,
        None => layers.effective(c.tenant(), p.team.as_deref(), p.agent.as_deref()).await?,
    }))
}

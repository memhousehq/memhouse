// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! Layered policies for MemHouse (POL-06): a tenant's policy with a layer per team and a layer per
//! agent, merged for each caller, with every conflict between two layers reported together with the
//! rule that decides it.
//!
//! A team is the `team` attribute of a principal, an agent is a principal id. A principal has one
//! team, so a caller is under at most three layers: the tenant's policy (`org`), its team's and
//! its own. Two team layers never meet in one request. A lower layer may only tighten what governs
//!, so a caller under a layer is never allowed more than the tenant's policy allows.
//!
//! - [`LayeredPolicies`] is the engine's `PolicyLayers`: what a caller runs, on every request.
//! - [`Layers`] holds the commands: draft, validate, dry run, propose, approve, roll back, and the reports.
//! - [`http`] and [`cli`] put them on the API (`/v1/policy-layers`) and the command line.

mod author;
pub mod cli;
mod commands;
mod dry_run;
pub mod http;
mod merge;
mod phrases;
mod runtime;
mod spec;

pub use author::{
    schema_description, sentences as draft_sentences, DraftField, DraftOutcome, DraftReader, DraftRejected, DraftSentence, DraftStatus, DraftUsage, PolicyDraft,
    PolicyDraftRequest, SpecField, SPEC_FIELDS,
};
pub use commands::{LayerDiffRequest, LayerValidation, LayerVersion, LayeredStatus, Layers};
pub use dry_run::{
    DryRunCoverage, DryRunGate, DryRunOutcome, DryRunProbe, DryRunRecall, DryRunSample, DryRunWriteChange, DryRunWrites, PolicyDryRun, PolicyDryRunRequest, PolicyDryRunSummary,
    Settings,
};
pub use merge::{ConflictRule, EffectiveField, LayerRef, LayerStatus, PolicyConflict, PolicyConflictReport, PolicyEffective, COMBINED};
pub use runtime::{LayeredPolicies, TeamRead};
pub use spec::{Layer, LayerSpec};

use memhouse_core::Engine;
use std::sync::Arc;

/// The engine, with policy layers.
pub fn layered(engine: Engine) -> Engine {
    engine.with_policy_layers(Arc::new(LayeredPolicies::default()))
}

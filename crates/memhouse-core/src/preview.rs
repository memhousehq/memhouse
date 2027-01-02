// SPDX-License-Identifier: Apache-2.0
//! What another policy would do, asked of the code that does it: how a stored record would pass
//! the write gate, and what a recall would return, under a policy that is not active.
//!
//! Nothing is changed by asking, and nothing counts as traffic: no audit event, no recall
//! explanation, no metric and no usage is recorded. Who asks is expected to audit that it did. An
//! answer that would need a model for the gate is not given.

use crate::caller::{entry_under, Caller};
use crate::classify::{Classification, RuleClassifier};
use crate::config::ClassifierKind;
use crate::engine::Origin;
use crate::identity::{perm, Identity, Principal, PrincipalKind};
use crate::intake::{Entry, Item};
use crate::policy::{Approver, CompiledPolicy};
use crate::types::{Hit, Memory, MemoryStatus, NewMemory, RecallRequest, Statement};
use crate::Engine;
use serde_json::{json, Value};
use std::sync::Arc;

/// A statement the gate read when the record was written, answered again without a model.
struct StoredStatement(Statement);

#[async_trait::async_trait]
impl crate::traits::Classifier for StoredStatement {
    fn id(&self) -> String {
        "stored".into()
    }
    async fn classify(&self, _text: &str, _kind: crate::types::MemoryKind, _lang: &crate::lang::Detected) -> anyhow::Result<Classification> {
        Ok(Classification { statement: self.0, confidence: 1.0, reason: "stored".into() })
    }
}

impl Engine {
    /// The engine that serves the database now, asked rather than used. A handover that begins
    /// meanwhile is not followed: a recall then fails, and its caller sees that it did.
    fn previewing(&self) -> Engine {
        let mut e = self.now().clone();
        (e.preview, e.explain_recalls, e.handover) = (true, false, None);
        e
    }

    /// A stored record as the write gate would leave it (its `status`, and why it is held in
    /// `metadata.held`) were it written now under `policy` by `writer`; without one, by the
    /// operator. `derived`: background work wrote it. The statement is the one the gate read when
    /// the record was written, else the rules read it; `None` when a model would be asked.
    pub async fn gate_preview(&self, policy: &CompiledPolicy, record: &Memory, writer: Option<&Principal>, derived: bool) -> anyhow::Result<Option<Memory>> {
        let mut e = self.previewing();
        let stored = record.metadata.get("statement").and_then(Value::as_str).and_then(Statement::parse);
        e.classifier = match stored {
            Some(s) => Arc::new(StoredStatement(s)),
            None if !policy.of(record.kind).gate.judges_statements() || self.cfg.intake.classifier == ClassifierKind::Rules => Arc::new(RuleClassifier),
            None => return Ok(None),
        };
        let approves = |approver: Approver| match writer {
            Some(p) => p.kind.permissions().iter().any(|s| s == perm::REVIEW) && (approver == Approver::Reviewer || p.kind == PrincipalKind::Admin),
            None => true,
        };
        let propose_only = writer.is_some_and(|p| p.kind == PrincipalKind::Agent && !p.can_commit);
        let entry = if derived { Entry::Commit } else { entry_under(policy, record.kind, propose_only, approves) };
        let mut m = record.clone();
        m.status = MemoryStatus::Candidate;
        if !m.metadata.is_object() {
            m.metadata = json!({});
        }
        let mut item = Item::new(NewMemory::new(m, String::new()), None, vec![]);
        item.derived = derived;
        let mut items = [item];
        e.gate_stage(policy, entry, &mut items, std::time::Instant::now(), &Origin::Given).await?;
        let [item] = items;
        Ok(Some(item.rec.memory))
    }

    /// What a recall of `tenant` would return under `policy`, for the caller `who` as it would be
    /// authorized now, or for the operator. A recall that would be answered empty and degraded is
    /// an error, and so is one the caller may not make.
    pub async fn recall_preview(&self, tenant: &str, policy: Arc<CompiledPolicy>, who: Option<Identity>, mut req: RecallRequest) -> anyhow::Result<Vec<Hit>> {
        req.tenant = Some(tenant.to_string());
        let engine = self.previewing().with_policy_pin(tenant, policy);
        let r = match who {
            Some(who) => Caller { engine, who, purpose: None, relationships_at: 0 }.recall(req).await?,
            None => engine.recall(req).await?,
        };
        Ok(r.hits)
    }
}

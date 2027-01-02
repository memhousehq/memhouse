// SPDX-License-Identifier: Apache-2.0
//! A verified caller's view of the engine: the only way transports reach it (security baseline
//! rule 1). Every method asks the [`Authorizer`](crate::access::Authorizer) first, then runs the
//! operation with the decision's constraints injected: the principal's tenant, its verified user
//! and agent, its scope filter and its denied labels. Values the caller supplied for those are
//! checked, never trusted (GOV-02). A denial is audited (`access.denied`) and fails closed.

use crate::access::{AccessRequest, Decision, Operation, UNDECIDED};
use crate::admin::{
    AdvisorReport, EvalRunInfo, EvalSuiteInfo, EvalTrend, KeyCreated, KeyInfo, KeyRequest, KeyRevoked, KeyRotateRequest, PrincipalInfo, PrincipalRequest, SessionClosed,
    SessionInfo,
};
use crate::config::Admission;
use crate::engine::{Engine, Entry, Page};
use crate::error;
use crate::identity::{perm, CredentialCommit, Identity, PrincipalKind, TokenResponse, Via};
use crate::links::{LinkList, LinkRemoved, LinkRequest};
use crate::policy::{Approver, HeldTeam, Partition, TypeGate};
use crate::policy::{
    CompiledPolicy, PolicyDiff, PolicyDiffRequest, PolicySpec, PolicySpecRecord, PolicySpecRequest, PolicyStatus, PolicyTarget, PolicyValidation, RollbackRequest,
};
use crate::relations::{Relationship, RelationshipFilter, RelationshipPage, RelationshipRequest, RelationshipsEnded};
use crate::types::*;
use serde_json::json;
use uuid::Uuid;

pub struct Caller {
    pub engine: Engine,
    pub who: Identity,
    /// What the caller says it needs the access for; see [`AccessRequest::purpose`].
    pub purpose: Option<String>,
    /// See [`AccessRequest::relationships_at`].
    pub relationships_at: u64,
}

/// How a write of a kind enters under a policy (MEM-01): the type's gate decides who commits,
/// and the policy's admission whether ordinary proposals wait for review. `propose_only` is the
/// access decision's (an agent without a commit grant); `approves` says whether the writer may
/// commit a type whose gate is an approval. One function for the write path and for the preview
/// of another policy ([`crate::preview`]).
pub(crate) fn entry_under(policy: &CompiledPolicy, kind: MemoryKind, propose_only: bool, approves: impl Fn(Approver) -> bool) -> Entry {
    let rules = policy.of(kind);
    let proposed = match policy.policy.write_gate.admission {
        Admission::Auto => Entry::ProposeAdmit,
        Admission::Review => Entry::Propose,
    };
    match rules.gate {
        // Committed as written or on a verified source: nothing for a reviewer to judge.
        TypeGate::None | TypeGate::Source => {
            if propose_only {
                Entry::ProposeAdmit
            } else {
                Entry::Commit
            }
        }
        TypeGate::Full | TypeGate::Explicit => {
            if propose_only {
                proposed
            } else {
                Entry::Commit
            }
        }
        // A proposal waits for explicit confirmation, whatever the admission setting (MEM-02).
        TypeGate::Confirmation => {
            if propose_only {
                Entry::Propose
            } else {
                Entry::Commit
            }
        }
        // Only the type's approver commits; everyone else proposes (MEM-03).
        TypeGate::Approval => {
            if approves(rules.access.approver) {
                Entry::Commit
            } else {
                Entry::Propose
            }
        }
    }
}

impl Caller {
    pub fn tenant(&self) -> &str {
        &self.who.principal.tenant
    }

    /// The authorizer's decision, with what the caller stated for the whole call.
    async fn ask(&self, req: &AccessRequest) -> Decision {
        let req = AccessRequest { purpose: self.purpose.clone(), relationships_at: self.relationships_at, ..req.clone() };
        self.engine.authorizer.authorize(&self.who, &req).await
    }

    /// The error of a denial. One that could not be decided is no refusal: it can be tried again.
    fn refused(d: &Decision) -> anyhow::Error {
        let why = d.reasons.join("; ");
        if d.rule == UNDECIDED {
            error::unavailable(why)
        } else {
            error::forbidden(why)
        }
    }

    /// Ask the authorizer; audit and refuse a denial.
    #[tracing::instrument(name = "memhouse.authorize", skip_all, fields(memhouse.principal = %self.who.id(), memhouse.op = tracing::field::Empty, memhouse.rule = tracing::field::Empty, memhouse.allowed = tracing::field::Empty))]
    pub async fn decide(&self, req: &AccessRequest) -> anyhow::Result<Decision> {
        let d = self.ask(req).await;
        let span = tracing::Span::current();
        span.record("memhouse.op", req.op.map(|o| o.name()).unwrap_or_default().as_str());
        span.record("memhouse.rule", d.rule.as_str());
        span.record("memhouse.allowed", d.allowed);
        if !d.allowed {
            self.denied(req, &d).await;
            return Err(Self::refused(&d));
        }
        self.with_policy(req, d).await
    }

    /// The tenant's policy narrows a decision further (G08): labels it denies are neither written
    /// nor read.
    async fn with_policy(&self, req: &AccessRequest, mut d: Decision) -> anyhow::Result<Decision> {
        let policy = self.engine.policy_for_actor(&d.tenant, Some(self.who.id())).await?;
        if let Some(l) = req.labels.iter().find(|l| policy.policy.recall.denied_labels.contains(l)) {
            d.allowed = false;
            d.rule = "policy".into();
            d.reasons.push(format!("label {l} is denied by policy {}", policy.version));
            tracing::Span::current().record("memhouse.rule", "policy");
            tracing::Span::current().record("memhouse.allowed", false);
            self.denied(req, &d).await;
            return Err(error::forbidden(d.reasons.join("; ")));
        }
        d.denied_labels = crate::engine::with_policy_labels(&d.denied_labels, &policy);
        Ok(d)
    }

    /// The tenant's policies (G08).
    pub async fn policy_status(&self) -> anyhow::Result<PolicyStatus> {
        self.decide(&AccessRequest::new(Operation::PolicyRead)).await?;
        self.engine.policy_status(self.tenant()).await
    }

    pub async fn policy_validate(&self, spec: &PolicySpec) -> anyhow::Result<PolicyValidation> {
        self.decide(&AccessRequest::new(Operation::PolicyRead)).await?;
        Ok(PolicyValidation::of(self.engine.policy_validate(self.tenant(), spec)))
    }

    pub async fn policy_diff(&self, req: &PolicyDiffRequest) -> anyhow::Result<PolicyDiff> {
        self.decide(&AccessRequest::new(Operation::PolicyRead)).await?;
        self.engine.policy_diff(self.tenant(), req).await
    }

    /// Propose a spec; the caller is recorded as proposer.
    pub async fn policy_propose(&self, req: &PolicySpecRequest) -> anyhow::Result<PolicySpecRecord> {
        self.decide(&AccessRequest::new(Operation::PolicyPropose)).await?;
        self.engine.policy_propose(self.tenant(), &req.spec, self.who.id(), req.note.as_deref()).await
    }

    /// Approve a proposed version; the caller is the named approver.
    pub async fn policy_approve(&self, version: u32) -> anyhow::Result<CompiledPolicy> {
        self.decide(&AccessRequest::new(Operation::PolicyApprove)).await?;
        self.engine.policy_approve(self.tenant(), version, self.who.id()).await
    }

    pub async fn policy_rollback(&self, req: &RollbackRequest) -> anyhow::Result<CompiledPolicy> {
        self.decide(&AccessRequest::new(Operation::PolicyApprove)).await?;
        let to = req.to.as_deref().map(PolicyTarget::parse).transpose()?;
        self.engine.policy_rollback(self.tenant(), to, self.who.id()).await
    }

    /// The tenant's installed template, its installs and what can be installed (TPL-01).
    /// Needs `policy:read`, as reading the policy does.
    pub async fn templates(&self) -> anyhow::Result<crate::template_install::TemplateList> {
        self.decide(&AccessRequest::new(Operation::PolicyRead)).await?;
        self.engine.template_list(self.tenant()).await
    }

    /// A built-in package or one of the server's registry, read from disk.
    async fn template_package(&self, name: &str, version: Option<String>) -> anyhow::Result<crate::template_pkg::Package> {
        let (cfg, name) = (self.engine.cfg.clone(), name.to_string());
        tokio::task::spawn_blocking(move || crate::template_install::resolve(&cfg, &name, version.as_deref())).await?
    }

    /// Install or upgrade a template for the caller's tenant. An install proposes and
    /// approves the package's policy in one step, so it needs both `policy:propose` and
    /// `policy:approve`; the caller is recorded as the one who did both.
    pub async fn template_install(
        &self,
        name: &str,
        req: &crate::template_install::TemplateInstallRequest,
        upgrade: bool,
    ) -> anyhow::Result<crate::template_install::TemplateResult> {
        self.decide(&AccessRequest::new(Operation::PolicyPropose)).await?;
        self.decide(&AccessRequest::new(Operation::PolicyApprove)).await?;
        let opts = crate::template_install::InstallOptions { allow_unsigned: req.allow_unsigned, replace: req.replace };
        if upgrade {
            // The highest version available must be higher than the installed one; the engine says so if not.
            if req.replace {
                return Err(crate::error::invalid("`replace` is for an install: an upgrade moves the installed template to a higher version"));
            }
            let package = self.template_package(name, req.version.clone()).await?;
            self.engine.template_upgrade(self.tenant(), &package, self.who.id(), opts).await
        } else {
            let package = self.template_package(name, req.version.clone()).await?;
            self.engine.template_install(self.tenant(), &package, self.who.id(), opts).await
        }
    }

    /// Take back the tenant's active install of a template. Needs `policy:approve`, as a
    /// policy rollback does.
    pub async fn template_rollback(&self, name: &str) -> anyhow::Result<crate::template_install::TemplateResult> {
        self.decide(&AccessRequest::new(Operation::PolicyApprove)).await?;
        self.engine.template_rollback(self.tenant(), name, self.who.id()).await
    }

    /// The MCP instructions for this caller: the guidance of the template installed for its
    /// tenant, or of the configuration's template when none is installed (or the store
    /// cannot be read: an agent is never left without instructions).
    pub async fn guidance(&self) -> String {
        match self.engine.template_active(self.tenant()).await {
            Ok(Some(installed)) => crate::templates::guidance_of(&self.engine.cfg, &installed.template()),
            Ok(None) => crate::templates::guidance(&self.engine.cfg),
            Err(e) => {
                tracing::warn!("the tenant's installed template could not be read, so the configured template's guidance is given: {e:#}");
                crate::templates::guidance(&self.engine.cfg)
            }
        }
    }

    async fn denied(&self, req: &AccessRequest, d: &Decision) {
        // Nobody asked for it: it is what a caller would be told under another policy.
        if self.engine.preview {
            return;
        }
        crate::metrics::inc("memhouse_refused_total", &[("kind", "access"), ("reason", d.rule.as_str())], 1.0);
        let detail = json!({ "op": req.op.map(|o| o.name()), "rule": d.rule, "reasons": d.reasons, "key": self.who.key_id, "authorizer": self.engine.authorizer.name() });
        if let Err(e) = self.engine.store.audit(self.who.id(), "access.denied", self.tenant(), req.subject.as_deref(), None, detail).await {
            tracing::error!("audit of a denial failed: {e:#}");
        }
    }

    /// A record the caller may see, or `not_found` (a hidden record is never confirmed to exist).
    async fn visible(&self, op: Operation, id: Uuid) -> anyhow::Result<(Memory, Decision)> {
        self.visible_as(op, id, true).await
    }

    /// `audited`: whether a denial is one of a request, or only of something that is left out.
    async fn visible_as(&self, op: Operation, id: Uuid, audited: bool) -> anyhow::Result<(Memory, Decision)> {
        let missing = || error::not_found(format!("memory {id} not found"));
        // Permission first, so a credential that may not do this learns nothing about the id.
        self.decide(&AccessRequest::new(op)).await?;
        // A write still in the intake queue reads as a candidate (CORE-02).
        let m = self.engine.get_record(self.tenant(), id).await?.ok_or_else(missing)?;
        let mut req = AccessRequest::new(op).record(&m);
        req.own_partition = self.own(&m);
        // A record of another agent that was shared with this one (INT-06) is read as shared,
        // not as a claim to that agent's scope. Reads only: a grant gives nothing else.
        let shared =
            if op.is_read() && self.who.principal.kind == PrincipalKind::Agent { self.engine.shared_agents(self.tenant(), self.who.id(), &m.subject).await? } else { vec![] };
        if let Some(agent) = m.scope.agent.as_deref().filter(|a| shared.contains(&shared_key(a, None)) || shared.contains(&shared_key(a, Some(m.kind)))) {
            if let Some(s) = req.scope.as_mut().filter(|s| s.agent.as_deref() == Some(agent)) {
                s.agent = None;
            }
        }
        let d = self.ask(&req).await;
        if !d.allowed {
            if audited {
                self.denied(&req, &d).await;
            }
            // Missing permission is no secret; subject, label, kind and scope rules are.
            return Err(if d.rule == "permission" || d.rule == UNDECIDED { Self::refused(&d) } else { missing() });
        }
        let mut d = self.with_policy(&AccessRequest::new(op), d).await?;
        d.shared_agents = shared;
        if !d.visible(&m) {
            return Err(missing());
        }
        Ok((m, d))
    }

    /// A record in the caller's own partition that the caller wrote (ACC-10): the id a write
    /// returned stays readable, revisable and forgettable by its author.
    fn own(&self, m: &Memory) -> bool {
        self.who.user.as_ref().is_some_and(|u| *u == m.subject && m.provenance.user.as_ref() == Some(u))
    }

    /// Reads by an agent also return what other agents shared with it (INT-06).
    async fn with_grants(&self, d: &mut Decision, subject: &str) -> anyhow::Result<()> {
        if self.who.principal.kind == PrincipalKind::Agent {
            d.shared_agents = self.engine.shared_agents(&d.tenant, self.who.id(), subject).await?;
        }
        Ok(())
    }

    /// How a write of a kind enters (MEM-01): the type's gate decides who commits, and the
    /// tenant's policy whether ordinary proposals wait for review.
    async fn entry(&self, d: &Decision, kind: MemoryKind) -> anyhow::Result<Entry> {
        let policy = self.engine.policy_for_actor(&d.tenant, Some(self.who.id())).await?;
        Ok(entry_under(&policy, kind, d.propose_only, |approver| self.approves(approver)))
    }

    /// A revision stays in its record's subject, so it may not turn the record into a type that
    /// is kept in its author's partition unless it is already there (ACC-10).
    async fn keeps_partition(&self, kind: MemoryKind, subject: &str) -> anyhow::Result<()> {
        let policy = self.engine.policy_for_actor(self.tenant(), Some(self.who.id())).await?;
        match &self.who.user {
            Some(u) if policy.of(kind).access.partition == Partition::Author && u != subject => {
                Err(error::invalid(format!("{kind} memory is kept in its author's partition ({u}); a revision stays in its record's subject, so write it with remember")))
            }
            _ => Ok(()),
        }
    }

    fn approves(&self, approver: Approver) -> bool {
        self.who.has(perm::REVIEW) && (approver == Approver::Reviewer || self.who.is_admin())
    }

    /// An agent's writes of a type that is private to its agent are scoped to it (INT-06).
    fn agent_private(&self, policy: &CompiledPolicy, kind: MemoryKind, scope: &mut Option<Scope>) {
        if policy.of(kind).access.agent_private && self.who.principal.kind == PrincipalKind::Agent {
            let s = scope.get_or_insert_with(Scope::default);
            if s.agent.is_none() {
                s.agent = Some(self.who.id().to_string());
            }
        }
    }

    pub async fn remember(&self, mut req: RememberRequest) -> anyhow::Result<RememberResult> {
        let kind = req.kind.unwrap_or(MemoryKind::Semantic);
        let policy = self.engine.policy_for_actor(self.tenant(), Some(self.who.id())).await?;
        let mut subject = self.engine.subject(&req.subject);
        let mut a = AccessRequest::new(Operation::Remember);
        // ACC-10: a type kept in its author's partition is stored with the verified user it is
        // written for, whatever subject the request named; the author is on the record either way.
        if policy.of(kind).access.partition == Partition::Author && req.supersedes.is_none() {
            if let Some(u) = &self.who.user {
                subject = u.clone();
                a.own_partition = true;
            }
        }
        self.agent_private(&policy, kind, &mut req.scope);
        let mut a = a.subject(&subject).tenant(&req.tenant);
        a.kinds = vec![kind];
        a.labels = req.labels.clone();
        a.scope = req.scope.clone();
        a.user = req.user.clone();
        let d = self.decide(&a).await?;
        if let Some(old) = req.supersedes {
            self.keeps_partition(kind, &subject).await?;
            let (m, _) = self.visible(Operation::Revise, old).await?;
            if m.subject != subject {
                return Err(error::invalid("supersedes names a memory of another subject"));
            }
        }
        req.tenant = Some(d.tenant.clone());
        req.subject = Some(subject);
        req.actor = Some(self.who.id().into());
        req.user = self.who.user.clone();
        self.engine.remember_with(req, self.entry(&d, kind).await?).await
    }

    /// Promote records to another type (MEM-05): the caller must see every source and may write
    /// the target type, with the sources' labels, at the target scope.
    pub async fn promote(&self, mut req: PromoteRequest) -> anyhow::Result<RememberResult> {
        let kind = req.kind;
        if req.sources.is_empty() || req.sources.len() > crate::promote::MAX_SOURCES {
            return Err(error::invalid(format!("a promotion names 1 to {} source records", crate::promote::MAX_SOURCES)));
        }
        let mut sources = Vec::with_capacity(req.sources.len());
        for id in &req.sources {
            sources.push(self.visible(Operation::Promote, *id).await?.0);
        }
        let policy = self.engine.policy_for_actor(self.tenant(), Some(self.who.id())).await?;
        // ACC-10: a type kept in its author's partition is not promoted into another subject's.
        if policy.of(kind).access.partition == Partition::Author {
            if let Some(u) = self.who.user.as_ref().filter(|u| **u != sources[0].subject) {
                return Err(error::invalid(format!("{kind} memory is kept in its author's partition ({u}); a promotion stays in its sources' subject, so write it with remember")));
            }
        }
        let mut scope = match req.scope.take() {
            Some(s) => Some(s),
            None => Some(Engine::promotion_scope(&sources)?).filter(|s| !s.is_empty()),
        };
        self.agent_private(&policy, kind, &mut scope);
        let mut a = AccessRequest::new(Operation::Promote).subject(&sources[0].subject).tenant(&req.tenant);
        a.kinds = vec![kind];
        a.labels = sources.iter().flat_map(|m| m.labels.iter().cloned()).chain(req.labels.iter().cloned()).collect();
        a.scope = scope.clone();
        a.user = req.user.clone();
        let d = self.decide(&a).await?;
        req.tenant = Some(d.tenant.clone());
        req.scope = Some(scope.unwrap_or_default());
        req.actor = Some(self.who.id().into());
        req.user = self.who.user.clone();
        self.engine.promote_with(req, self.entry(&d, kind).await?).await
    }

    /// The preferences of a subject as they apply to the caller (MEM-04): per key, the one at the
    /// narrowest scope the caller is in. `session` adds that session's own preferences.
    pub async fn preferences(&self, subject: &str, key: Option<&str>, session: Option<String>) -> anyhow::Result<Vec<EffectivePreference>> {
        let mut a = AccessRequest::new(Operation::Recall).subject(subject);
        a.kinds = vec![MemoryKind::Preference];
        a.scope = session.map(|s| Scope { session: Some(s), ..Default::default() });
        let mut d = self.decide(&a).await?;
        self.with_grants(&mut d, subject).await?;
        let reader = crate::preference::Reader { scope: &d.scope, denied_labels: &d.denied_labels, shared_agents: &d.shared_agents, include_stale: false };
        self.engine.effective_preferences(&d.tenant, subject, key, &reader).await
    }

    /// Share one agent's agent-scoped memory with another (INT-06).
    pub async fn grant_create(&self, req: &GrantRequest) -> anyhow::Result<Grant> {
        self.decide(&AccessRequest::new(Operation::GrantManage)).await?;
        self.engine.grant_create(self.tenant(), req, self.who.id()).await
    }

    pub async fn grants(&self) -> anyhow::Result<Vec<Grant>> {
        self.decide(&AccessRequest::new(Operation::GrantManage)).await?;
        self.engine.grant_list(self.tenant()).await
    }

    pub async fn grant_revoke(&self, id: Uuid) -> anyhow::Result<()> {
        self.decide(&AccessRequest::new(Operation::GrantManage)).await?;
        self.engine.grant_revoke(self.tenant(), id, self.who.id()).await
    }

    /// Record a relationship between a principal or group and a group or subject (ACC-01).
    pub async fn relationship_create(&self, req: &RelationshipRequest) -> anyhow::Result<Relationship> {
        self.decide(&AccessRequest::new(Operation::RelationshipManage)).await?;
        self.engine.relationship_create(self.tenant(), req, self.who.id()).await
    }

    pub async fn relationships(&self, filter: &RelationshipFilter, ended: bool, limit: usize, cursor: Option<Uuid>) -> anyhow::Result<RelationshipPage> {
        self.decide(&AccessRequest::new(Operation::RelationshipManage)).await?;
        self.engine.relationship_list(self.tenant(), filter, ended, limit, cursor).await
    }

    pub async fn relationship_end(&self, filter: &RelationshipFilter) -> anyhow::Result<RelationshipsEnded> {
        self.decide(&AccessRequest::new(Operation::RelationshipManage)).await?;
        self.engine.relationship_end(self.tenant(), filter, self.who.id()).await
    }

    /// Link a subject to another (ACC-06): needs writing of the first and reading of the second.
    pub async fn link_create(&self, req: &LinkRequest) -> anyhow::Result<Link> {
        self.may_link(req).await?;
        if let Some(id) = req.memory_id {
            let (m, _) = self.visible(Operation::Get, id).await?;
            if m.subject != req.subject {
                return Err(error::invalid(format!("record {id} is not one of {}", req.subject)));
            }
        }
        self.engine.link_create(self.tenant(), req, self.who.id()).await
    }

    /// Remove a link: needs what making it needs, so the answer tells nobody of a link they could
    /// not see.
    pub async fn link_remove(&self, req: &LinkRequest) -> anyhow::Result<LinkRemoved> {
        self.may_link(req).await?;
        self.engine.link_remove(self.tenant(), req, self.who.id()).await
    }

    async fn may_link(&self, req: &LinkRequest) -> anyhow::Result<()> {
        self.decide(&AccessRequest::new(Operation::Remember).subject(&req.subject)).await?;
        self.decide(&AccessRequest::new(Operation::List).subject(&req.linked_subject)).await?;
        Ok(())
    }

    /// The links of a subject that the caller may follow: those to subjects it may read, and whose
    /// record, if they have one, it may read.
    pub async fn links(&self, subject: &str) -> anyhow::Result<LinkList> {
        self.decide(&AccessRequest::new(Operation::List).subject(subject)).await?;
        let mut links = vec![];
        for link in self.engine.store.links(self.tenant(), subject).await? {
            let d = self.ask(&AccessRequest::new(Operation::List).subject(&link.linked_subject)).await;
            if d.rule == UNDECIDED {
                return Err(Self::refused(&d));
            }
            if !d.allowed {
                continue;
            }
            if let Some(id) = link.memory_id {
                match self.visible_as(Operation::Get, id, false).await {
                    Ok(_) => {}
                    Err(e) if error::code_of(&e) == error::ErrorCode::NotFound => continue,
                    Err(e) => return Err(e),
                }
            }
            links.push(link);
        }
        Ok(LinkList { links })
    }

    pub async fn revise(&self, mut req: ReviseRequest) -> anyhow::Result<RememberResult> {
        let (old, _) = self.visible(Operation::Revise, req.id).await?;
        let kind = req.kind.unwrap_or(old.kind);
        self.keeps_partition(kind, &old.subject).await?;
        // A scope given with the revision is completed like a new write's: an agent's revision of
        // an agent-private type stays the agent's. Without one the old scope is inherited.
        if req.scope.is_some() {
            let policy = self.engine.policy_for_actor(self.tenant(), Some(self.who.id())).await?;
            self.agent_private(&policy, kind, &mut req.scope);
        }
        let mut a = AccessRequest::new(Operation::Revise).record(&old).tenant(&req.tenant);
        a.own_partition = self.own(&old);
        a.kinds = vec![kind];
        a.labels = req.labels.clone().unwrap_or(old.labels.clone());
        if let Some(s) = &req.scope {
            a.scope = Some(s.clone());
        }
        a.user = req.user.clone();
        let d = self.decide(&a).await?;
        req.tenant = Some(d.tenant.clone());
        req.actor = Some(self.who.id().into());
        req.user = self.who.user.clone();
        self.engine.revise_with(req, self.entry(&d, kind).await?).await
    }

    pub async fn ingest(&self, mut req: IngestRequest) -> anyhow::Result<IngestResult> {
        let subject = self.engine.subject(&req.subject);
        let policy = self.engine.policy_for_actor(self.tenant(), Some(self.who.id())).await?;
        self.agent_private(&policy, MemoryKind::Episodic, &mut req.scope);
        let mut a = AccessRequest::new(Operation::Ingest).subject(&subject).tenant(&req.tenant);
        a.kinds = vec![MemoryKind::Episodic];
        a.labels = req.labels.clone();
        a.scope = req.scope.clone();
        a.user = req.user.clone();
        let d = self.decide(&a).await?;
        req.tenant = Some(d.tenant.clone());
        req.subject = Some(subject);
        req.actor = Some(self.who.id().into());
        req.user = self.who.user.clone();
        // The episodic gate decides, like any type's: under its own gate (`source`) rounds are
        // admitted by the engine; a tenant that raised it to confirmation or approval gets review.
        let entry = self.entry(&d, MemoryKind::Episodic).await?;
        self.engine.ingest_with(req, entry).await
    }

    pub async fn recall(&self, mut req: RecallRequest) -> anyhow::Result<RecallResult> {
        let subject = self.engine.subject(&req.subject);
        let mut a = AccessRequest::new(Operation::Recall).subject(&subject).tenant(&req.tenant);
        a.kinds = req.kinds.clone().unwrap_or_default();
        a.scope = req.scope.clone();
        let mut d = self.decide(&a).await?;
        self.with_grants(&mut d, &subject).await?;
        // What was asked for, before this subject's decision narrows it: each org subject's
        // decision is taken on the same request.
        let (asked_kinds, asked_scope) = (req.kinds.clone(), req.scope.clone());
        req.tenant = Some(d.tenant.clone());
        req.subject = Some(subject);
        req.scope = Some(d.scope.clone()).filter(|s| !s.is_empty());
        if req.kinds.is_none() && !d.kinds.is_empty() {
            req.kinds = Some(d.kinds.clone());
        }
        req.actor = Some(self.who.id().into());
        // TPL-02, the org partition: the subjects the policy names are searched too, each
        // only when the authorizer lets this caller recall it, with that decision's labels,
        // kinds and scope, and the grants given to the caller for that subject: neither a
        // decision nor a grant about the customer says anything about another subject.
        // Not being let is not a refusal of this recall, so nothing is audited as one: the
        // caller asked for its subject and gets it.
        let policy = self.engine.policy_for_actor(&d.tenant, Some(self.who.id())).await?;
        let mut org = vec![];
        for o in policy.policy.recall.org_subjects.iter().filter(|o| Some(*o) != req.subject.as_ref()) {
            let mut a = AccessRequest::new(Operation::Recall).subject(o);
            a.kinds = asked_kinds.clone().unwrap_or_default();
            a.scope = asked_scope.clone();
            let mut od = self.ask(&a).await;
            if od.allowed && od.tenant == d.tenant {
                self.with_grants(&mut od, o).await?;
                org.push(crate::engine::OrgRead {
                    subject: o.clone(),
                    denied_labels: crate::engine::with_policy_labels(&od.denied_labels, &policy),
                    // Of the kinds asked for: what the customer's decision made of them says
                    // nothing about this subject.
                    // An empty list asks for no kind, not for all of them.
                    kinds: match asked_kinds.clone() {
                        None => Some(od.kinds).filter(|k| !k.is_empty()),
                        Some(asked) => Some(asked.into_iter().filter(|k| od.kinds.is_empty() || od.kinds.contains(k)).collect()),
                    },
                    scope: od.scope,
                    shared_agents: od.shared_agents,
                });
            }
        }
        let ctx = crate::engine::RecallContext {
            principal: self.who.id().into(),
            user: self.who.user.clone(),
            denied_labels: d.denied_labels,
            authorizer: self.engine.authorizer.name().into(),
            purpose: self.purpose.clone(),
            relationships: d.relationships,
            shared_agents: d.shared_agents,
            org: Some(org),
        };
        self.engine.recall_with(req, ctx).await
    }

    /// File-touched recall (TPL-05): the memories linked to files an agent opened or edited,
    /// under the same access decision as a recall of the repository. The files' states are
    /// recorded first (staleness, TPL-04) when the caller may also write; a caller that may
    /// only read gets the comparison for its own answer, and nothing is recorded.
    pub async fn file_touched(&self, mut req: FileTouchedRequest) -> anyhow::Result<FileTouchedResult> {
        let subject = self.engine.subject(&req.subject);
        let mut a = AccessRequest::new(Operation::Recall).subject(&subject).tenant(&req.tenant);
        a.scope = req.scope.clone();
        let mut d = self.decide(&a).await?;
        self.with_grants(&mut d, &subject).await?;
        // Not a refusal when it is missing, so nothing is audited as one: the read still answers.
        let mark = self.ask(&AccessRequest::new(Operation::CodeObserve).subject(&subject).tenant(&req.tenant)).await.allowed;
        req.tenant = Some(d.tenant.clone());
        req.subject = Some(subject);
        req.actor = Some(self.who.id().into());
        let ctx = crate::engine::RecallContext {
            principal: self.who.id().into(),
            user: self.who.user.clone(),
            denied_labels: d.denied_labels.clone(),
            authorizer: self.engine.authorizer.name().into(),
            purpose: self.purpose.clone(),
            relationships: d.relationships.clone(),
            shared_agents: d.shared_agents.clone(),
            org: Some(vec![]),
        };
        self.engine.file_touched_with(req, &d, ctx, mark).await
    }

    /// Files changed in batch (TPL-04): staleness is recorded for every file named. The answer
    /// lists only what the caller may recall; a caller that may not read gets none of it.
    pub async fn files_changed(&self, req: FilesChangedRequest) -> anyhow::Result<FilesChangedResult> {
        let subject = self.engine.subject(&req.subject);
        let d = self.decide(&AccessRequest::new(Operation::CodeObserve).subject(&subject).tenant(&req.tenant)).await?;
        // It goes into the audit log as given: a commit id or a word, not a text.
        if req.reason.as_ref().is_some_and(|r| r.chars().count() > 200) {
            return Err(error::invalid("reason is at most 200 characters; the limit is 200"));
        }
        let why = json!({ "event": "files.changed", "reason": req.reason });
        let changes = self.engine.files_observed(&d.tenant, &subject, &req.files, self.who.id(), why).await?;
        let read = self.ask(&AccessRequest::new(Operation::Recall).subject(&subject)).await;
        if !read.allowed || changes.is_empty() {
            return Ok(FilesChangedResult::default());
        }
        let mut read = self.with_policy(&AccessRequest::new(Operation::Recall), read).await?;
        self.with_grants(&mut read, &subject).await?;
        let mut ids: Vec<Uuid> = changes.iter().map(|c| c.id).collect();
        ids.sort();
        ids.dedup();
        // What a recall could give this caller now: a candidate, a quarantined record, or one
        // outside its validity window or past its expiry is not named.
        let now = chrono::Utc::now();
        let seen: std::collections::HashSet<Uuid> =
            self.engine.store.get_many(&d.tenant, &ids).await?.into_iter().filter(|m| crate::staleness::recallable_now(m, &read, now)).map(|m| m.id).collect();
        let changes: Vec<RefChange> = changes.into_iter().filter(|c| seen.contains(&c.id)).collect();
        // Counted per memory, by its state before and after the request: a memory that was
        // stale already did not become stale because another of its files changed too.
        let count = |pick: &dyn Fn(&RefChange) -> bool| changes.iter().filter(|c| pick(c)).map(|c| c.id).collect::<std::collections::HashSet<_>>().len() as u64;
        Ok(FilesChangedResult { flagged: count(&|c| !c.was_stale && c.stale), cleared: count(&|c| c.was_stale && !c.stale), changes })
    }

    /// Confirm that a memory still holds for its files as they are now (TPL-04). The caller
    /// must see the record and may write in its subject.
    pub async fn revalidate(&self, req: RevalidateRequest) -> anyhow::Result<RevalidateResult> {
        let (m, _) = self.visible(Operation::Revalidate, req.id).await?;
        let mut a = AccessRequest::new(Operation::Revalidate).record(&m).tenant(&req.tenant);
        a.own_partition = self.own(&m);
        let d = self.decide(&a).await?;
        self.engine.revalidate(&d.tenant, &m, req.code_refs.as_deref(), self.who.id()).await
    }

    /// A recall's explanation (GOV-04), for the principal that recalled or an auditor. Others get
    /// `not_found`; exclusions for state, access and labels are listed by id only to auditors.
    pub async fn explain(&self, id: Uuid) -> anyhow::Result<RecallExplanation> {
        self.decide(&AccessRequest::new(Operation::Explain)).await?;
        let auditor = self.who.has(perm::AUDIT);
        let missing = || error::not_found(format!("recall {id} not found"));
        let record = self.engine.recall_record(self.tenant(), id).await?.ok_or_else(missing)?;
        if record.principal != self.who.id() && !auditor {
            return Err(missing());
        }
        // Whoever may no longer recall about the subject doesn't read there what it once recalled.
        if !auditor && !self.ask(&AccessRequest::new(Operation::Recall).subject(&record.subject)).await.allowed {
            return Err(missing());
        }
        self.engine.explain(record, auditor).await
    }

    pub async fn get(&self, id: Uuid) -> anyhow::Result<Memory> {
        Ok(self.visible(Operation::Get, id).await?.0)
    }

    pub async fn list(&self, subject: String, kinds: Option<Vec<MemoryKind>>, include_inactive: bool, limit: usize, cursor: Option<&str>) -> anyhow::Result<MemoryPage> {
        let mut a = AccessRequest::new(Operation::List).subject(&subject);
        a.kinds = kinds.clone().unwrap_or_default();
        let mut d = self.decide(&a).await?;
        self.with_grants(&mut d, &subject).await?;
        let kinds = kinds.or_else(|| Some(d.kinds.clone()).filter(|k| !k.is_empty()));
        let page = Page { kinds, include_inactive, limit, denied_labels: d.denied_labels.clone(), scope: d.scope.clone(), shared_agents: d.shared_agents.clone() };
        self.engine.list_page_with(Some(d.tenant), subject, page, cursor).await
    }

    /// The pre-v1 list: offset paging; without a subject, over every subject (only for a caller
    /// whose subjects are `*`).
    pub async fn list_offset(&self, subject: Option<String>, kinds: Option<Vec<MemoryKind>>, include_inactive: bool, limit: usize, offset: usize) -> anyhow::Result<Vec<Memory>> {
        let mut a = AccessRequest::new(Operation::List);
        a.subject = Some(subject.clone().unwrap_or_else(|| "*".into()));
        a.kinds = kinds.clone().unwrap_or_default();
        let mut d = self.decide(&a).await?;
        if let Some(s) = &subject {
            self.with_grants(&mut d, s).await?;
        }
        let q = ListQuery {
            tenant: d.tenant.clone(),
            subject,
            kinds: kinds.or_else(|| Some(d.kinds.clone()).filter(|k| !k.is_empty())),
            include_inactive,
            limit: limit.clamp(1, 1000),
            offset,
            before: None,
            denied_labels: d.denied_labels.clone(),
            scope: d.scope.clone(),
            shared_agents: d.shared_agents.clone(),
            session: None,
            tags: None,
            live_at: None,
            fresh_only: false,
            occurred: None,
        };
        self.engine.store.list(&q).await
    }

    pub async fn forget(&self, mut req: ForgetRequest) -> anyhow::Result<ForgetResult> {
        let named: Vec<(ForgetScope, Option<String>)> = [
            req.id.map(|i| (ForgetScope::Record, Some(i.to_string()))),
            req.subject.clone().map(|s| (ForgetScope::Subject, Some(s))),
            req.user.clone().map(|u| (ForgetScope::User, Some(u))),
            req.agent.clone().map(|a| (ForgetScope::Agent, Some(a))),
            req.source.clone().map(|s| (ForgetScope::Source, Some(s))),
            req.untrusted.clone().map(|s| (ForgetScope::Untrusted, Some(s))),
            req.all.then_some((ForgetScope::Tenant, None)),
        ]
        .into_iter()
        .flatten()
        .collect();
        let [(scope, target)] = named.as_slice() else {
            return Err(error::invalid("forget needs exactly one of id, subject, user, agent, source, untrusted or all"));
        };
        let mut a = AccessRequest::new(Operation::Forget(*scope)).tenant(&req.tenant);
        a.target = target.clone();
        match scope {
            ForgetScope::Record => {
                let id = req.id.expect("named");
                match self.visible(Operation::Forget(ForgetScope::Record), id).await {
                    Ok((m, _)) => {
                        a.own_partition = self.own(&m);
                        a = a.record(&m);
                    }
                    // A keyed retry of a forget that succeeded finds the record gone: the engine
                    // answers it from the stored response (or with `not_found`).
                    Err(e) if req.request_key.is_some() && error::code_of(&e) == error::ErrorCode::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            ForgetScope::Subject => a.subject = target.clone(),
            _ => {}
        }
        let d = self.decide(&a).await?;
        req.tenant = Some(d.tenant);
        req.actor = Some(self.who.id().into());
        self.engine.forget_by(req).await
    }

    pub async fn relabel(&self, req: RelabelRequest) -> anyhow::Result<Memory> {
        let (m, _) = self.visible(Operation::Relabel, req.id).await?;
        let mut a = AccessRequest::new(Operation::Relabel).record(&m);
        a.labels = m.labels.iter().chain(&req.labels).cloned().collect();
        self.decide(&a).await?;
        let mut labels = req.labels.clone();
        labels.sort();
        labels.dedup();
        if labels.iter().any(|l| l.trim().is_empty() || l.len() > 80) {
            return Err(error::invalid("labels must be 1 to 80 characters"));
        }
        self.engine.store.set_labels(self.tenant(), m.id, &labels).await?;
        self.engine.working.drop_record(m.id);
        self.engine.store.audit(self.who.id(), "memory.relabel", self.tenant(), Some(&m.subject), Some(m.id), json!({ "from": m.labels, "to": labels })).await?;
        self.engine.store.get(self.tenant(), m.id).await?.ok_or_else(|| error::not_found(format!("memory {} not found", m.id)))
    }

    pub async fn review(&self, req: ReviewRequest) -> anyhow::Result<ReviewResult> {
        let began = std::time::Instant::now();
        let r = self.review_as_asked(req).await;
        // A reviewer's decision is an operation of theirs in the usage meter (ECON-01).
        self.engine.meter_op(began, self.tenant(), self.who.id(), "review", r.as_ref().map(|_| "ok").unwrap_or_else(|e| error::code_of(e).as_str()));
        r
    }

    async fn review_as_asked(&self, req: ReviewRequest) -> anyhow::Result<ReviewResult> {
        let (m, _) = self.visible(Operation::Review, req.id).await?;
        let a = AccessRequest::new(Operation::Review).record(&m);
        let mut d = self.decide(&a).await?;
        // The type says who settles its candidates: taxonomic terms are an administrator's (MEM-03).
        let approver = self.engine.policy_for_actor(&d.tenant, Some(self.who.id())).await?.of(m.kind).access.approver;
        if !self.approves(approver) {
            d.allowed = false;
            d.rule = "approver".into();
            d.reasons = vec![format!("{} memory is approved by an administrator", m.kind)];
            self.denied(&a, &d).await;
            return Err(error::forbidden(d.reasons.join("; ")));
        }
        if let Some(content) = req.content.as_deref() {
            if req.action != ReviewAction::Commit {
                return Err(error::invalid("content is given with action commit: it is the wording to approve; expected no content with reject"));
            }
            // The new wording is a write of the reviewer's in the record's subject, under the
            // record's labels and scope: authorized as one, and gated as one by the engine.
            let mut w = AccessRequest::new(Operation::Remember).record(&m);
            w.own_partition = self.own(&m);
            self.decide(&w).await?;
            return self.engine.rephrase(self.tenant(), &m, content, self.who.id(), self.who.user.clone(), req.reason.as_deref()).await;
        }
        let (status, superseded) = match req.action {
            ReviewAction::Commit => self.engine.admit(self.tenant(), m.id, self.who.id()).await?,
            ReviewAction::Reject => (self.engine.reject(self.tenant(), m.id, self.who.id(), req.reason.as_deref().unwrap_or("rejected by a reviewer")).await?, None),
        };
        Ok(ReviewResult { id: m.id, status, superseded, rephrased_from: None })
    }

    /// Apply what a connector reported about an outside object to the commitments that name
    /// it (TR-TPL-05), as this caller: each commitment is changed only if the authorizer lets
    /// the caller write in its subject, under its labels and scope, as it would a revision,
    /// and commit there: an agent that only proposes settles nothing.
    /// One the caller may not change is left as it is and counted in `refused`; the refusal
    /// is audited by the authorizer (`access.denied`), as every refused write is. `found` is
    /// what [`Self::commitments_linked`] read for `req`.
    ///
    /// The caller's principal is read again before each batch is authorized and written: one
    /// that was disabled or narrowed in between changes nothing more than the batch under way.
    pub async fn commitments_settle(
        &self,
        req: &crate::commitment::SettleRequest,
        found: Vec<Memory>,
        fence: Option<&crate::commitment::ProviderFence>,
    ) -> anyhow::Result<crate::commitment::SettleReport> {
        let mut report = crate::commitment::SettleReport::default();
        self.commitments_settle_into(req, found, fence, &mut report).await?;
        Ok(report)
    }

    /// [`Self::commitments_settle`] for a caller that counts what was done also when it fails
    /// part of the way: the batches written before the failure stay written, and are in `report`.
    pub async fn commitments_settle_into(
        &self,
        req: &crate::commitment::SettleRequest,
        mut found: Vec<Memory>,
        fence: Option<&crate::commitment::ProviderFence>,
        report: &mut crate::commitment::SettleReport,
    ) -> anyhow::Result<()> {
        for _ in 0..crate::commitment::SETTLE_ROUNDS {
            let mut round = crate::commitment::SettleReport::default();
            let mut failed = None;
            for batch in found.chunks(crate::commitment::SETTLE_BATCH) {
                let done = async { self.as_stored().await?.settle_batch(req, batch, fence).await };
                match done.await {
                    Ok(b) => round.add_batch(b),
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                }
            }
            *report += round;
            if let Some(e) = failed {
                return Err(e);
            }
            if report.lost == 0 {
                return Ok(());
            }
            // Something changed under the plan: accepted, reworded into another record,
            // relabelled, settled by another run. What the report means now, and whether it is
            // this caller's to apply, is decided on what is there now.
            found = self.commitments_linked(req).await?;
        }
        // The caller applies the report again: a sync does not go on to the next event.
        anyhow::bail!("{} commitments of {} {} kept changing while they were settled", report.lost, req.reference.object, req.reference.id)
    }

    /// This caller with its principal as it is stored now; refused when that is disabled. An
    /// identity that is stored nowhere (an operator at the command line) stays as it is.
    async fn as_stored(&self) -> anyhow::Result<Caller> {
        let mut who = self.who.clone();
        if let Some(p) = self.engine.store.principal_get(self.who.id()).await?.filter(|p| p.tenant == self.tenant()) {
            if p.disabled_at.is_some() {
                return Err(error::forbidden(format!("principal {} is disabled", p.id)));
            }
            who.principal = p;
        }
        Ok(Caller { engine: self.engine.clone(), who, purpose: self.purpose.clone(), relationships_at: self.relationships_at })
    }

    async fn settle_batch(
        &self,
        req: &crate::commitment::SettleRequest,
        batch: &[Memory],
        fence: Option<&crate::commitment::ProviderFence>,
    ) -> anyhow::Result<crate::commitment::SettleReport> {
        let mut allowed = vec![];
        for m in batch.iter().filter(|m| m.tenant == self.tenant()) {
            if self.may_settle(m).await? {
                allowed.push(m.id);
            }
        }
        self.engine.commitments_settle(self.tenant(), req, self.who.id(), fence, &allowed, batch).await
    }

    /// Whether this caller may settle `m`; a refusal is audited.
    async fn may_settle(&self, m: &Memory) -> anyhow::Result<bool> {
        let a = AccessRequest::new(Operation::Revise).record(m);
        match self.decide(&a).await {
            // Like a revision: not one the decision's own limits hide. And there is no
            // proposing here: a settlement takes effect at once, so one whose writes are
            // proposals (GOV-08) settles nothing. Both refusals are audited here, since the
            // authorizer allowed the operation.
            Ok(d) if d.visible(m) && !d.propose_only => Ok(true),
            Ok(d) => {
                let (rule, why) = if d.visible(m) {
                    ("propose_only", "the caller's writes are proposals; settling a commitment commits it")
                } else {
                    ("visibility", "the record is outside what this decision lets the caller see")
                };
                let refused = Decision { allowed: false, rule: rule.into(), reasons: vec![why.into()], ..d };
                self.denied(&a, &refused).await;
                Ok(false)
            }
            Err(e) if error::code_of(&e) == error::ErrorCode::Forbidden => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// What [`Engine::commitments_linked`] reads for `req`, with the commitments that are still
    /// in the intake queue stored first. One that was accepted is a promise already, and a
    /// sync goes on to the next event after this one: missed here, it would run out as overdue
    /// although its object is done. Only those this caller may settle are waited for: the
    /// writes of a subject it has no part in don't hold it up.
    pub async fn commitments_linked(&self, req: &crate::commitment::SettleRequest) -> anyhow::Result<Vec<Memory>> {
        let mut ours = vec![];
        for m in self.engine.commitments_queued(self.tenant(), req).await? {
            if self.may_settle(&m).await? {
                ours.push(m);
            }
        }
        self.engine.commitments_store(self.tenant(), &ours).await?;
        self.engine.commitments_linked(self.tenant(), req).await
    }

    /// The records waiting for a reviewer (GOV-11): candidates and quarantined records of the
    /// subjects the caller may use, newest first. Needs `memory:review`.
    pub async fn review_queue(&self, statuses: Vec<MemoryStatus>, subject: Option<String>, limit: usize, cursor: Option<&str>) -> anyhow::Result<MemoryPage> {
        let mut a = AccessRequest::new(Operation::Review);
        a.subject = subject.clone();
        let d = self.decide(&a).await?;
        let statuses = if statuses.is_empty() { vec![MemoryStatus::Candidate, MemoryStatus::Quarantined] } else { statuses };
        if let Some(s) = statuses.iter().find(|s| !matches!(s, MemoryStatus::Candidate | MemoryStatus::Quarantined)) {
            return Err(error::invalid(format!("the review queue holds candidate and quarantined records; expected one of them, not {}", s.as_str())));
        }
        let p = &self.who.principal;
        let visible = |m: &Memory| p.may_use_subject(&m.subject) && d.visible(m);
        self.engine.review_queue_page(&d.tenant, &statuses, subject.as_deref(), limit, cursor, &visible).await
    }

    /// Open a console session with the key just presented (T3). Any key may: the session has
    /// that key's permissions and nothing more. Audited as `session.login`.
    pub async fn session_open(&self, presented: &str) -> anyhow::Result<(String, SessionInfo)> {
        self.decide(&AccessRequest::new(Operation::Session)).await?;
        let (secret, session) = self.engine.auth.session_open(&self.who, presented).await?;
        self.engine.store.audit(self.who.id(), "session.login", self.tenant(), None, None, json!({ "key": session.key_id, "expires_at": session.expires_at })).await?;
        let info = self.session_info(&secret, session.expires_at);
        Ok((secret, info))
    }

    /// The caller may use the session routes at all: any credential that carries a permission.
    pub async fn session_allowed(&self) -> anyhow::Result<()> {
        self.decide(&AccessRequest::new(Operation::Session)).await.map(drop)
    }

    /// What the console shows of its session, with the CSRF token of that session.
    pub fn session_info(&self, secret: &str, expires_at: chrono::DateTime<chrono::Utc>) -> SessionInfo {
        let p = &self.who.principal;
        SessionInfo {
            principal: p.id.clone(),
            kind: p.kind.as_str().into(),
            tenant: p.tenant.clone(),
            scopes: self.who.scopes.clone(),
            expires_at,
            idle_secs: self.engine.cfg.server.session_idle_secs,
            csrf_token: crate::identity::csrf_token(secret),
        }
    }

    /// End the caller's session (log out). Audited as `session.logout`.
    pub async fn session_close(&self, secret: &str) -> anyhow::Result<SessionClosed> {
        self.session_allowed().await?;
        let closed = self.engine.auth.session_close(secret).await?;
        if closed {
            self.engine.store.audit(self.who.id(), "session.logout", self.tenant(), None, None, json!({ "key": self.who.key_id })).await?;
        }
        Ok(SessionClosed { closed })
    }

    /// The tenant's principals. Needs `principal:manage`.
    pub async fn principals(&self) -> anyhow::Result<Vec<PrincipalInfo>> {
        self.decide(&AccessRequest::new(Operation::PrincipalManage)).await?;
        Ok(self.engine.principal_list(self.tenant()).await?.into_iter().map(PrincipalInfo::from).collect())
    }

    /// A key of a principal acts with that principal's subjects, labels and kinds, whatever
    /// permissions it carries: a caller gets (or hands out) one only for a principal that has
    /// no more access than the caller itself, by the rule of [`Self::within_own`]. Otherwise a
    /// restricted administrator would mint itself a key of an unrestricted one.
    /// What it answers is what the key's write is held to ([`Self::held_to_own_layers`]).
    async fn target_within_own(&self, principal: &str) -> anyhow::Result<Vec<HeldTeam>> {
        let stored = self.engine.store.principal_get(principal).await?.filter(|p| p.tenant == self.tenant());
        let held = self.held_as_read(principal, stored.as_ref().map(|p| p.team.as_deref()), None).await?;
        // Not this tenant's, or none: the engine answers `not_found` for both.
        if let Some(p) = stored {
            self.within_own(&PrincipalRequest { subjects: p.subjects, kinds: p.kinds, denied_labels: p.denied_labels, ..Default::default() })?;
        }
        Ok(held)
    }

    /// The same for the policy layers a caller is under (POL-06), for a principal that is, or is to be, in each of `teams`; the team whose layer
    /// holds the caller, if one does.
    async fn under_own_layers(&self, id: &str, teams: &[Option<&str>]) -> anyhow::Result<Option<String>> {
        match &self.engine.policy_layers {
            Some(l) => l.may_manage(&self.engine, &self.who.principal, id, teams).await,
            None => Ok(None),
        }
    }

    /// The same for a write to the principal as it is stored, which is to leave it in the team
    /// `asked` (none: in the one it is in): the layer that holds it now is the one that says who
    /// may change it. What it answers is what the write is held to: a move
    /// of the caller or of the principal after this check refuses the write, instead of being
    /// undone by it or adding a permission the caller never had together with the others. The teams
    /// may have been read at two moments; the write finds both as they were read, or is refused.
    async fn held_to_own_layers(&self, id: &str, asked: Option<Option<&str>>) -> anyhow::Result<Vec<HeldTeam>> {
        // Another tenant's is for the engine to answer.
        let stored = self.engine.store.principal_get(id).await?.filter(|p| p.tenant == self.tenant());
        self.held_as_read(id, stored.as_ref().map(|p| p.team.as_deref()), asked).await
    }

    /// [`Self::held_to_own_layers`] for a principal read already: `stored` is its team, or `None`
    /// for an id that is no principal of the tenant.
    async fn held_as_read(&self, id: &str, stored: Option<Option<&str>>, asked: Option<Option<&str>>) -> anyhow::Result<Vec<HeldTeam>> {
        let target = HeldTeam { principal: id.to_string(), team: stored.map(|t| t.map(str::to_string)) };
        let teams: Vec<Option<&str>> = stored.into_iter().chain(asked).collect();
        if teams.is_empty() {
            return Ok(vec![target]);
        }
        let Some(own) = self.under_own_layers(id, &teams).await? else { return Ok(vec![]) };
        Ok(vec![HeldTeam { principal: self.who.id().to_string(), team: Some(Some(own)) }, target])
    }

    /// A caller gives a principal no more than it has itself: subjects within its own, at
    /// least its own denied labels, kinds within its own.
    fn within_own(&self, req: &PrincipalRequest) -> anyhow::Result<()> {
        let me = &self.who.principal;
        let covered = |pattern: &str| match pattern.strip_suffix('*') {
            Some(prefix) => me.subjects.iter().any(|s| s == "*" || s.strip_suffix('*').is_some_and(|mine| prefix.starts_with(mine))),
            None => me.may_use_subject(pattern),
        };
        let asked: Vec<String> = if req.subjects.is_empty() { vec!["*".into()] } else { req.subjects.clone() };
        if let Some(s) = asked.iter().find(|s| !covered(s)) {
            return Err(error::forbidden(format!("subjects {s} are outside this principal's own subjects")));
        }
        if let Some(l) = me.denied_labels.iter().find(|l| !req.denied_labels.contains(l)) {
            return Err(error::forbidden(format!("label {l} is denied to this principal, so it is denied to the principals it manages")));
        }
        if !me.kinds.is_empty() && (req.kinds.is_empty() || req.kinds.iter().any(|k| !me.kinds.contains(k))) {
            return Err(error::forbidden("kinds must be within this principal's own kinds"));
        }
        Ok(())
    }

    /// Create a principal or replace its attributes. Audited as `principal.put`.
    pub async fn principal_put(&self, id: &str, req: &PrincipalRequest) -> anyhow::Result<PrincipalInfo> {
        self.decide(&AccessRequest::new(Operation::PrincipalManage)).await?;
        self.within_own(req)?;
        let held = self.held_to_own_layers(id, Some(req.team.as_deref())).await?;
        Ok(self.engine.principal_put_held(self.tenant(), id, req, self.who.id(), &held).await?.into())
    }

    /// Disable or enable a principal. Audited as `principal.disable` or `principal.enable`.
    pub async fn principal_set_disabled(&self, id: &str, disabled: bool) -> anyhow::Result<PrincipalInfo> {
        self.decide(&AccessRequest::new(Operation::PrincipalManage)).await?;
        if disabled && id == self.who.id() {
            return Err(error::invalid("a principal does not disable itself; expected another principal"));
        }
        let held = self.held_to_own_layers(id, None).await?;
        Ok(self.engine.principal_set_disabled_held(self.tenant(), id, disabled, self.who.id(), &held).await?.into())
    }

    /// The keys of the tenant's principals, without secrets.
    pub async fn keys(&self, principal: Option<&str>) -> anyhow::Result<Vec<KeyInfo>> {
        self.decide(&AccessRequest::new(Operation::PrincipalManage)).await?;
        let now = chrono::Utc::now();
        Ok(self.engine.key_list(self.tenant(), principal).await?.iter().map(|k| KeyInfo::of(k, now)).collect())
    }

    /// Create a key; it carries at most the caller's own permissions.
    pub async fn key_create(&self, req: &KeyRequest) -> anyhow::Result<KeyCreated> {
        self.decide(&AccessRequest::new(Operation::PrincipalManage)).await?;
        let held = self.target_within_own(&req.principal).await?;
        let expires = req.expires_in_secs.map(|s| chrono::Duration::seconds(s.min(10 * 365 * 86_400) as i64));
        let (k, key) = self.engine.key_create_held(self.tenant(), &req.principal, req.scopes.clone(), expires, self.who.id(), Some(&self.who.scopes), &held).await?;
        Ok(KeyCreated { key, info: KeyInfo::of(&k, chrono::Utc::now()), replaces: None, old_expires_at: None })
    }

    pub async fn key_revoke(&self, id: &str) -> anyhow::Result<KeyRevoked> {
        self.decide(&AccessRequest::new(Operation::PrincipalManage)).await?;
        let held = match self.engine.store.api_key_get(id).await? {
            Some(k) => self.held_to_own_layers(&k.principal_id, None).await?,
            None => vec![],
        };
        self.engine.key_revoke_held(self.tenant(), id, self.who.id(), &held).await?;
        Ok(KeyRevoked { revoked: id.to_string() })
    }

    /// Replace a key; the caller must carry every permission of it, since it gets the new one.
    pub async fn key_rotate(&self, id: &str, req: &KeyRotateRequest) -> anyhow::Result<KeyCreated> {
        self.decide(&AccessRequest::new(Operation::PrincipalManage)).await?;
        let held = match self.engine.store.api_key_get(id).await? {
            Some(k) => self.target_within_own(&k.principal_id).await?,
            None => vec![],
        };
        let grace = chrono::Duration::seconds(req.grace_secs.unwrap_or(86_400).min(30 * 86_400) as i64);
        let (k, key, until) = self.engine.key_rotate_held(self.tenant(), id, grace, self.who.id(), Some(&self.who.scopes), &held).await?;
        Ok(KeyCreated { key, info: KeyInfo::of(&k, chrono::Utc::now()), replaces: Some(id.to_string()), old_expires_at: Some(until) })
    }

    /// The tenant's evaluation suites (QUAL-11). Needs `ops:read`.
    pub async fn eval_suites(&self) -> anyhow::Result<Vec<EvalSuiteInfo>> {
        self.decide(&AccessRequest::new(Operation::EvalRead)).await?;
        self.engine.eval_suite_infos(self.tenant()).await
    }

    /// Stored replays, newest first.
    pub async fn eval_runs(&self, suite: Option<&str>, limit: usize) -> anyhow::Result<Vec<EvalRunInfo>> {
        self.decide(&AccessRequest::new(Operation::EvalRead)).await?;
        Ok(self.engine.store.eval_runs(self.tenant(), suite, limit.clamp(1, 1000)).await?.iter().map(EvalRunInfo::from).collect())
    }

    /// The quality metrics of each suite by policy version (QUAL-11), from the latest 1000 replays.
    pub async fn eval_trend(&self, suite: Option<&str>) -> anyhow::Result<EvalTrend> {
        self.decide(&AccessRequest::new(Operation::EvalRead)).await?;
        Ok(crate::admin::trend(&self.engine.store.eval_runs(self.tenant(), suite, 1000).await?))
    }

    /// The tenant's context providers with their sync state (G23). Needs `ops:read`. A
    /// provider's row names the environment variable of its credential, never the credential.
    ///
    /// The counts of the id map are of the whole map, as the counts of [`Caller::stats`] are
    /// of the whole tenant: numbers, no subject. A sync's cursor and the text of its error
    /// are another matter: a cursor can hold the id of the object a page ended at, and an
    /// error names the object it stopped at. A caller who may not use every subject the
    /// provider writes gets neither.
    pub async fn providers(&self) -> anyhow::Result<Vec<crate::provider::ProviderInfo>> {
        self.decide(&AccessRequest::new(Operation::ProviderRead)).await?;
        let mut all = self.engine.provider_infos(self.tenant()).await?;
        let mine = &self.who.principal.subjects;
        for p in &mut all {
            let prefix = &p.provider.config.subject_prefix;
            if !mine.iter().any(|s| s == "*" || s.strip_suffix('*').is_some_and(|pre| prefix.starts_with(pre))) {
                p.provider.state.cursor = None;
                if p.provider.state.error.is_some() {
                    p.provider.state.error = Some("not shown: the error can name objects outside this principal's subjects".into());
                }
            }
        }
        Ok(all)
    }

    /// One page of a provider's external-id map: identifiers and states, no content. Only
    /// the rows of subjects the caller may use, as [`Caller::subjects`] lists only those: a
    /// row names a subject, the object's id outside and the record's id here, and `ops:read`
    /// does not lift a principal's subject restriction.
    pub async fn provider_ids(&self, name: &str, cursor: Option<&str>, limit: usize) -> anyhow::Result<crate::provider::ExternalIdPage> {
        self.decide(&AccessRequest::new(Operation::ProviderRead)).await?;
        let p = &self.who.principal;
        let visible = |e: &crate::provider::ExternalId| p.may_use_subject(&e.subject);
        // A principal of every subject reads the map as it is, one store read a page.
        let filter: Option<&(dyn Fn(&crate::provider::ExternalId) -> bool + Sync)> = if p.subjects.iter().any(|s| s == "*") { None } else { Some(&visible) };
        self.engine.provider_ids_where(self.tenant(), name, cursor, limit, filter).await
    }

    /// The profile advisor's report (PROF-11). Needs `ops:read`.
    pub async fn advisor(&self) -> anyhow::Result<AdvisorReport> {
        self.decide(&AccessRequest::new(Operation::Advisor)).await?;
        self.engine.advisor(self.tenant()).await
    }

    /// Issue a short-lived agent token (GOV-13). The token's user is verified: the calling user
    /// itself, or one named by an admin or by an agent trusted to act for users.
    pub async fn issue_token(&self, req: TokenRequest) -> anyhow::Result<TokenResponse> {
        self.decide(&AccessRequest::new(Operation::IssueToken)).await?;
        let p = &self.who.principal;
        let agent = match (p.kind, &req.agent) {
            (PrincipalKind::Agent, None) => p.clone(),
            (PrincipalKind::Agent, Some(a)) if *a == p.id => p.clone(),
            (PrincipalKind::Agent, Some(a)) => return Err(error::forbidden(format!("an agent can only get tokens for itself, not {a}"))),
            (_, None) => return Err(error::invalid("name the agent the token is for")),
            (_, Some(a)) => match self.engine.store.principal_get(a).await? {
                Some(ag) if ag.kind == PrincipalKind::Agent && ag.tenant == p.tenant && ag.disabled_at.is_none() => ag,
                _ => return Err(error::not_found(format!("no active agent {a} in this tenant"))),
            },
        };
        // A token acts as its agent, under that agent's layers: as with a key, a caller held by a
        // layer gets one only for an agent the layer holds too, and still does when the token's
        // audit event is written.
        let held = if agent.id == p.id { vec![] } else { self.held_as_read(&agent.id, Some(agent.team.as_deref()), None).await? };
        let user = match (p.kind, &req.user) {
            (PrincipalKind::User, Some(u)) if Some(u) != self.who.user.as_ref() => return Err(error::forbidden("a user's token acts for that user only")),
            (PrincipalKind::User, _) => self.who.user.clone(),
            (PrincipalKind::Admin, u) => u.clone().or(self.who.user.clone()),
            (PrincipalKind::Agent, Some(u)) if p.act_as || self.who.user.as_ref() == Some(u) => Some(u.clone()),
            (PrincipalKind::Agent, Some(_)) => return Err(error::forbidden("this agent may not state which user it acts for (act_as)")),
            (PrincipalKind::Agent, None) => self.who.user.clone(),
        };
        // A token carries at most what both the caller and the agent's role allow, and can't
        // issue further tokens.
        let passable: Vec<String> = self.who.scopes.iter().filter(|s| agent.kind.permissions().contains(s) && s.as_str() != perm::TOKEN).cloned().collect();
        let scopes = match req.scopes {
            None => passable,
            Some(asked) => {
                if let Some(s) = asked.iter().find(|s| !passable.contains(s)) {
                    return Err(error::forbidden(format!("permission {s} can't be passed to this token")));
                }
                asked
            }
        };
        let issuing = self.who.key_id.clone().ok_or_else(|| error::forbidden("this credential can't issue tokens"))?;
        let ttl = req.ttl_secs.unwrap_or(self.engine.cfg.access.token_ttl_secs);
        let t = self.engine.auth.sign(&agent, user, scopes, &issuing, ttl).await?;
        let event =
            crate::policy::policy_event(self.who.id(), "token.issue", json!({ "agent": t.agent, "user": t.user, "scopes": t.scopes, "expires_at": t.expires_at, "key": issuing }));
        // Not answered before it is audited: a token whose event is refused was never handed out.
        self.engine.store.credential_commit(&CredentialCommit { tenant: self.tenant(), if_teams: &held, put: None, end: None, audit: vec![event] }).await?;
        Ok(t)
    }

    pub async fn whoami(&self) -> anyhow::Result<WhoAmI> {
        let d = self.decide(&AccessRequest::new(Operation::Whoami)).await?;
        let p = &self.who.principal;
        let via = match self.who.via {
            Via::Key => "key",
            Via::Token => "token",
            Via::Bootstrap => "bootstrap",
            Via::Operator => "operator",
            Via::Session => "session",
        };
        Ok(WhoAmI {
            principal: p.id.clone(),
            kind: p.kind.as_str().into(),
            tenant: p.tenant.clone(),
            user: self.who.user.clone(),
            scopes: self.who.scopes.clone(),
            subjects: p.subjects.clone(),
            denied_labels: d.denied_labels,
            propose_only: d.propose_only,
            scope: {
                let own = |v: &Option<String>| v.clone().filter(|x| x != crate::access::NOBODY);
                Scope { org: own(&d.scope.org), team: own(&d.scope.team), agent: own(&d.scope.agent), user: own(&d.scope.user), session: None }
            },
            via: via.into(),
            expires_at: self.who.expires_at,
        })
    }

    pub async fn stats(&self) -> anyhow::Result<Stats> {
        self.decide(&AccessRequest::new(Operation::Stats)).await?;
        self.engine.store.stats(self.tenant()).await
    }

    /// The tenant's usage report (ECON-01) with its budget and quota state (ECON-06). Needs
    /// `ops:read`, as the other counts of the tenant do. It holds numbers and principal ids,
    /// no content.
    pub async fn usage(&self, q: &crate::economics::UsageQuery) -> anyhow::Result<crate::economics::UsageReport> {
        self.decide(&AccessRequest::new(Operation::Usage)).await?;
        self.engine.usage_report(self.tenant(), q).await
    }

    pub async fn subjects(&self) -> anyhow::Result<Vec<(String, i64)>> {
        self.decide(&AccessRequest::new(Operation::Subjects)).await?;
        let all = self.engine.store.subjects(self.tenant(), 500).await?;
        Ok(all.into_iter().filter(|(s, _)| self.who.principal.may_use_subject(s)).collect())
    }

    pub async fn audit_log(&self, limit: usize) -> anyhow::Result<Vec<AuditEvent>> {
        self.decide(&AccessRequest::new(Operation::Audit)).await?;
        self.engine.store.audit_log(self.tenant(), limit).await
    }

    pub async fn enrich_status(&self) -> anyhow::Result<EnrichStatus> {
        self.decide(&AccessRequest::new(Operation::EnrichStatus)).await?;
        self.engine.store.enrich_status(self.tenant(), None).await
    }
}

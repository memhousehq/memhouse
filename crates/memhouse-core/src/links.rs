// SPDX-License-Identifier: Apache-2.0
//! Links between subjects (ACC-06): a mother and her newborn, a company and its subsidiary. A link
//! is held by one subject and names another. It gives no access: a caller sees it only if it may
//! read both subjects, and asks for the other subject's memory like for any other's.

use crate::error;
use crate::intake::AuditEntry;
use crate::relations::{name, relation_name};
use crate::types::{ForgetScope, Link};
use crate::Engine;
use chrono::{SubsecRound, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

/// Link a subject to another (`POST /v1/links`), or name the link to remove
/// (`POST /v1/links/remove`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LinkRequest {
    /// The subject that holds the link.
    pub subject: String,
    /// The subject it leads to.
    pub linked_subject: String,
    /// What the other one is to it, such as `newborn`: lower-case letters, digits and `_`.
    pub link_type: String,
    /// The record of `subject` that justifies the link: deleting it deletes the link. Not used
    /// when a link is removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<Uuid>,
}

/// The answer to `GET /v1/subjects/{subject}/links`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LinkList {
    /// The links the caller may follow, by linked subject and type. Others are left out without a
    /// word about them.
    pub links: Vec<Link>,
}

/// The answer to `POST /v1/links/remove`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LinkRemoved {
    /// Whether there was such a link.
    pub removed: bool,
}

impl Engine {
    /// Link `subject` to another subject, in `subject`'s own partition (audited as
    /// `subject.link`). One that exists is returned as it is.
    pub async fn link_create(&self, tenant: &str, req: &LinkRequest, by: &str) -> anyhow::Result<Link> {
        name("subject", &req.subject)?;
        name("linked_subject", &req.linked_subject)?;
        relation_name(&req.link_type)?;
        if req.subject == req.linked_subject {
            return Err(error::invalid("a link joins two different subjects"));
        }
        let link = Link {
            tenant: tenant.into(),
            subject: req.subject.clone(),
            linked_subject: req.linked_subject.clone(),
            link_type: req.link_type.clone(),
            memory_id: req.memory_id,
            created_by: by.into(),
            created_at: Utc::now().trunc_subsecs(6),
        };
        self.store.link_create(&link, &entry("subject.link", req, by)).await
    }

    /// Remove a link (audited as `subject.unlink`). The links of a subject that a legal hold
    /// covers stay, as they do when the subject is erased.
    pub async fn link_remove(&self, tenant: &str, req: &LinkRequest, by: &str) -> anyhow::Result<LinkRemoved> {
        if self.store.held_count(tenant, ForgetScope::Subject, &req.subject).await? > 0 {
            return Err(error::conflict(format!("{} has records under a legal hold: its links stay until the hold is released", req.subject)));
        }
        let removed = self.store.link_delete(tenant, &req.subject, &req.linked_subject, &req.link_type, &entry("subject.unlink", req, by)).await?;
        Ok(LinkRemoved { removed })
    }
}

fn entry(action: &str, req: &LinkRequest, by: &str) -> AuditEntry {
    AuditEntry {
        actor: by.into(),
        action: action.into(),
        subject: Some(req.subject.clone()),
        memory_id: req.memory_id,
        detail: json!({ "linked_subject": req.linked_subject, "link_type": req.link_type }),
    }
}

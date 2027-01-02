// SPDX-License-Identifier: Apache-2.0
//! Writing and removing records inside a transaction the caller commits: one path for
//! `insert`, `import_records` and `apply_intake`, and one cascade for every kind of deletion.

use crate::governance::{counts_for, ledger_request};
use crate::util::*;
use crate::vector::{to_bits, to_half};
use crate::SqliteStore;
use chrono::{DateTime, SubsecRound, Utc};
use memhouse_core::format::RecordLine;
use memhouse_core::governance::{DeletionStep, KeptRow, RequestRowWhen, LEDGER_KEPT};
use memhouse_core::types::*;
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// A record and its vectors: one path for `insert` and `import_records`.
pub(crate) struct WriteRow<'a> {
    pub r: &'a RecordLine,
    pub embedding: Option<&'a [f32]>,
    pub alt: Option<&'a [f32]>,
}

// One argument per hashed field, in hash order; a struct would hide that order.
#[allow(clippy::too_many_arguments)]
pub(crate) fn audit_hash(prev: &str, at: &DateTime<Utc>, actor: &str, action: &str, tenant: &str, subject: Option<&str>, memory_id: Option<&str>, detail: &str) -> String {
    let mut h = Sha256::new();
    for part in [prev, &at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true), actor, action, tenant, subject.unwrap_or(""), memory_id.unwrap_or(""), detail] {
        h.update(part.as_bytes());
        h.update([0x1f]);
    }
    hex::encode(h.finalize())
}

/// One audit event, chained to the last (the caller's transaction holds the write lock, so no
/// other event can take the same predecessor).
pub(crate) fn audit_in(c: &Connection, actor: &str, action: &str, tenant: &str, subject: Option<&str>, memory_id: Option<Uuid>, detail: &serde_json::Value) -> anyhow::Result<()> {
    let detail = detail.to_string();
    let at = Utc::now().trunc_subsecs(6);
    let memory_id = memory_id.map(|u| u.to_string());
    let prev: String = first(c, "SELECT hash FROM mh_audit ORDER BY id DESC LIMIT 1", [], |r| Ok(r.get(0)?))?.unwrap_or_else(|| "genesis".into());
    let hash = audit_hash(&prev, &at, actor, action, tenant, subject, memory_id.as_deref(), &detail);
    exec(
        c,
        "INSERT INTO mh_audit (at, actor, action, tenant, subject, memory_id, detail, prev_hash, hash) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![us(at), actor, action, tenant, subject, memory_id, detail, prev, hash],
    )?;
    Ok(())
}

/// The record lines of new memories (the shape `write_rows` takes).
pub(crate) fn lines_of(records: &[NewMemory]) -> Vec<RecordLine> {
    records
        .iter()
        .map(|n| {
            let m = &n.memory;
            RecordLine {
                id: m.id,
                tenant: m.tenant.clone(),
                subject: m.subject.clone(),
                kind: m.kind,
                status: m.status,
                content: m.content.clone(),
                content_hash: n.content_hash.clone(),
                session_id: m.session_id.clone(),
                turn_ref: m.turn_ref.clone(),
                occurred_at: m.occurred_at,
                valid_from: m.valid_from,
                valid_to: m.valid_to,
                expires_at: m.expires_at,
                supersedes: m.supersedes,
                superseded_by: None,
                labels: m.labels.clone(),
                tags: m.tags.clone(),
                scope: m.scope.clone(),
                source: m.source.clone(),
                confidence: m.confidence,
                provenance: m.provenance.clone(),
                language: m.language.clone(),
                alt_hash: n.alt.as_ref().map(|(h, _)| h.clone()),
                structured: n.structured.clone(),
                code_refs: n.code_refs.clone(),
                metadata: m.metadata.clone(),
                created_at: m.created_at,
                updated_at: m.created_at,
            }
        })
        .collect()
}

pub(crate) fn write_rows_of<'a>(lines: &'a [RecordLine], records: &'a [NewMemory]) -> Vec<WriteRow<'a>> {
    lines.iter().zip(records).map(|(r, n)| WriteRow { r, embedding: n.embedding.as_deref(), alt: n.alt.as_ref().map(|(_, v)| v.as_slice()) }).collect()
}

/// The ids in one of the metadata links a deletion follows (`source_ids`, `promoted_from`): a list, the
/// keys of an object or one string, as on Postgres (`mh_memory_links`).
/// An id is indexed in the form a deletion looks it up by (`Uuid`'s lower-case text), however
/// the metadata spells it.
pub(crate) fn listed(metadata: &serde_json::Value, key: &str) -> Vec<String> {
    let canonical = |s: &str| Uuid::parse_str(s).map_or_else(|_| s.to_string(), |u| u.to_string());
    match metadata.get(key) {
        Some(serde_json::Value::Array(names)) => names.iter().filter_map(|v| v.as_str().map(canonical)).collect(),
        Some(serde_json::Value::Object(names)) => names.keys().map(|k| canonical(k)).collect(),
        Some(serde_json::Value::String(name)) => vec![canonical(name)],
        _ => vec![],
    }
}

/// Index the sources a record's metadata names (see `mh_source_ref`).
pub(crate) fn index_sources(c: &Connection, tenant: &str, id: &str, metadata: &serde_json::Value) -> anyhow::Result<()> {
    write_links(c, tenant, id, metadata)?;
    inherit_notes(c, tenant, id)
}

pub(crate) fn write_links(c: &Connection, tenant: &str, id: &str, metadata: &serde_json::Value) -> anyhow::Result<()> {
    for (key, via) in [("source_ids", "source"), ("promoted_from", "promoted")] {
        for source in listed(metadata, key) {
            exec(c, "INSERT OR IGNORE INTO mh_source_ref (memory_id, tenant, source_id, via) VALUES (?1, ?2, ?3, ?4)", params![id, tenant, source, via])?;
        }
    }
    Ok(())
}

/// What a step of a deletion goes on to from a record.
#[derive(Clone, Copy)]
pub(crate) struct Below {
    /// What was derived from it (`source_ids`).
    pub facts: bool,
    /// What was promoted from it (`promoted_from`).
    pub promotions: bool,
    /// What an earlier erasure of it left under a legal hold (`mh_deletion_kept`). As on Postgres only
    /// in the first step, and only of a forget that names the id: a record that goes for another reason
    /// may have the id of the erased one by now, and what was kept below the first is not below it.
    pub kept: bool,
}

/// `Below` over the alias `m`: `?1` is the tenant, `?2` a JSON list of ids, `?3` to `?5` the fields.
const BELOW_SQL: &str = "(m.id IN (SELECT r.memory_id FROM mh_source_ref r WHERE r.tenant = ?1 AND r.source_id IN (SELECT value FROM json_each(?2)) \
       AND ((?3 AND r.via = 'source') OR (?4 AND r.via = 'promoted'))) \
    OR (?5 AND m.id IN (SELECT k.memory_id FROM mh_deletion_kept k WHERE k.tenant = ?1 AND k.root_id IN (SELECT value FROM json_each(?2)) AND k.undecided = 0)))";

/// Write notes with `insert`, a statement into `mh_deletion_pending`. Each new one goes to the ledger
/// too, and so does its request, if the ledger has nothing of it yet: a backup taken before knows
/// neither (TR-WF-03). (A trigger on Postgres, `mh_deletion_pending_ledger`.)
fn note(c: &Connection, tenant: &str, insert: &str, params: impl rusqlite::Params) -> anyhow::Result<()> {
    let id = |r: &rusqlite::Row, n: usize| uuid_of(&r.get::<_, String>(n)?);
    let noted = rows(c, &format!("{insert} RETURNING request_id, memory_id, root_id"), params, |r| Ok((id(r, 0)?, id(r, 1)?, id(r, 2)?)))?;
    for (request, below, root) in &noted {
        exec(
            c,
            "INSERT INTO mh_deletion_ledger (at, tenant, subject, memory_id, scope, actor, detail) \
             SELECT ?1, m.tenant, m.subject, m.id, ?4, 'deletion', ?5 FROM mh_memory m WHERE m.tenant = ?2 AND m.id = ?3",
            params![now(), tenant, below.to_string(), LEDGER_KEPT, json(&KeptRow { request: *request, root: *root })?],
        )?;
    }
    for request in noted.iter().map(|n| n.0).collect::<std::collections::HashSet<_>>() {
        ledger_request(c, tenant, request, RequestRowWhen::First, None)?;
    }
    Ok(())
}

/// What is derived or promoted from a noted record comes under the same notes, whoever writes it, and
/// with it what names it already (an import brings records in any order). Another erasure may take the
/// noted record while a hold keeps the new one: the note goes with its record, and the request would
/// then be completed with the new one still there (GOV-09).
fn inherit_notes(c: &Connection, tenant: &str, id: &str) -> anyhow::Result<()> {
    let noted = first(
        c,
        "SELECT EXISTS (SELECT 1 FROM mh_source_ref r JOIN mh_deletion_pending p ON p.memory_id = r.source_id AND p.tenant = r.tenant WHERE r.memory_id = ?1 AND r.tenant = ?2) \
             OR EXISTS (SELECT 1 FROM mh_source_ref r JOIN mh_deletion_kept k ON k.memory_id = r.source_id AND k.tenant = r.tenant WHERE r.memory_id = ?1 AND r.tenant = ?2 AND r.via = 'promoted')",
        [id, tenant],
        |r| Ok(r.get::<_, bool>(0)?),
    )?;
    if noted != Some(true) {
        return Ok(());
    }
    let below = |promoted: &str| {
        format!(
            "WITH RECURSIVE below(id) AS (SELECT ?1 UNION SELECT r.memory_id FROM below b JOIN mh_source_ref r ON r.tenant = ?2 AND r.source_id = b.id {promoted}), \
             named(id) AS (SELECT DISTINCT r.source_id FROM mh_source_ref r WHERE r.memory_id = ?1 AND r.tenant = ?2 {promoted})"
        )
    };
    note(
        c,
        tenant,
        &format!(
            "{} INSERT OR IGNORE INTO mh_deletion_pending (tenant, request_id, memory_id, root_id, noted_at) \
             SELECT p.tenant, p.request_id, b.id, p.root_id, p.noted_at FROM below b JOIN named n JOIN mh_deletion_pending p ON p.memory_id = n.id AND p.tenant = ?2 WHERE p.memory_id <> b.id",
            below("")
        ),
        [id, tenant],
    )?;
    exec(
        c,
        &format!(
            "{} INSERT INTO mh_deletion_kept (tenant, root_id, memory_id, undecided) \
             SELECT k.tenant, k.root_id, b.id, k.undecided FROM below b JOIN named n JOIN mh_deletion_kept k ON k.memory_id = n.id AND k.tenant = ?2 \
              WHERE k.memory_id <> b.id AND k.root_id <> b.id \
             ON CONFLICT (root_id, memory_id) DO UPDATE SET undecided = min(undecided, excluded.undecided)",
            below("AND r.via = 'promoted'")
        ),
        [id, tenant],
    )?;
    Ok(())
}

/// Before the records `ids` go: the open requests that noted one of them, or that match one and wait for
/// its hold, are handed what a deletion of it would reach below it (GOV-09). Another erasure or retention may take a record that such a request waits for, and
/// what led from the request to what is left goes with it: the request would be completed with that
/// still there. Not for `erasing`, the request the records go for, which notes what it leaves itself.
/// (A trigger on Postgres, `mh_memory_pending_ad`. What goes too in the end loses its notes with it.)
pub(crate) fn hand_on(c: &Connection, tenant: &str, ids: &str, erasing: Option<Uuid>) -> anyhow::Result<()> {
    let erasing = erasing.map(|r| r.to_string());
    let open = "SELECT 1 FROM mh_deletion_request WHERE tenant = ?1 AND status <> 'completed' AND id IS NOT ?2";
    if first(c, open, params![tenant, erasing], |_| Ok(()))?.is_some() {
        let matched: String = [ForgetScope::Record, ForgetScope::User, ForgetScope::Agent, ForgetScope::Source, ForgetScope::Untrusted]
            .iter()
            // (An erasure of a subject or of the tenant takes what matches it, and nothing below that.)
            .map(|s| {
                let cond = if *s == ForgetScope::Record { "m.id = lower(d.value)".to_string() } else { crate::governance::scope_condition(*s).replace("?2", "d.value") };
                format!(" OR (d.scope = '{}' AND {cond})", s.as_str())
            })
            .collect();
        note(
            c,
            tenant,
            &format!(
                "WITH RECURSIVE claim(request_id, id, root_id, noted_at) AS ( \
                   SELECT p.request_id, p.memory_id, p.root_id, p.noted_at FROM mh_deletion_pending p WHERE p.tenant = ?1 AND p.memory_id IN (SELECT value FROM json_each(?2)) \
                   UNION SELECT d.id, m.id, m.id, ?4 FROM mh_deletion_request d JOIN mh_memory m ON m.tenant = d.tenant \
                     WHERE d.tenant = ?1 AND d.status <> 'completed' AND m.id IN (SELECT value FROM json_each(?2)) AND (0{matched})), \
                 below(request_id, id, root_id, noted_at, facts) AS ( \
                   SELECT request_id, id, root_id, noted_at, 1 FROM claim WHERE request_id IS NOT ?3 \
                   UNION SELECT b.request_id, r.memory_id, b.root_id, b.noted_at, 0 FROM below b JOIN mh_source_ref r ON r.tenant = ?1 AND r.source_id = b.id AND (b.facts OR r.via = 'promoted')) \
                 INSERT OR IGNORE INTO mh_deletion_pending (tenant, request_id, memory_id, root_id, noted_at) SELECT ?1, request_id, id, root_id, noted_at FROM below WHERE NOT facts"
            ),
            params![tenant, ids, erasing, now()],
        )?;
    }
    Ok(())
}

/// Take erased rounds out of the extraction jobs no worker has claimed yet, so that the other
/// rounds gathered in them (`[enrich] gather_tokens`) are still read. Run before the jobs that read,
/// or are reading, one of `ids` are looked up and dropped; a job left with no round goes there.
pub(crate) fn spare_waiting(c: &Connection, tenant: &str, ids: &str) -> anyhow::Result<()> {
    exec(
        c,
        "UPDATE mh_enrich_job SET round_ids = (SELECT json_group_array(value) FROM (SELECT value FROM json_each(mh_enrich_job.round_ids) \
           WHERE value NOT IN (SELECT value FROM json_each(?2)) ORDER BY key)) \
         WHERE tenant = ?1 AND status = 'pending' AND attempts = 0 AND cache_key IS NULL \
           AND EXISTS (SELECT 1 FROM json_each(round_ids) WHERE value IN (SELECT value FROM json_each(?2))) \
           AND EXISTS (SELECT 1 FROM json_each(round_ids) WHERE value NOT IN (SELECT value FROM json_each(?2)))",
        [tenant, ids],
    )?;
    Ok(())
}

/// Remove enrichment jobs and, with `purge`, the cached extraction of each.
pub(crate) fn drop_jobs(c: &Connection, jobs: &[(i64, Option<String>)], purge: bool) -> anyhow::Result<()> {
    for (id, cache_key) in jobs {
        exec(c, "DELETE FROM mh_enrich_job WHERE id = ?1", [id])?;
        // One key per model that read the session (see `Store::llm_cache_put_for`).
        for key in cache_key.iter().filter(|_| purge).flat_map(|keys| keys.split(',')) {
            exec(c, "DELETE FROM mh_llm_cache WHERE key = ?1", [key])?;
        }
    }
    Ok(())
}

/// The ledger rows of a single deletion (`delete_with`).
pub(crate) fn ledger_deleted(c: &Connection, tenant: &str, id: Uuid, subject: &str, gone: &[Uuid], kept_held: bool, actor: &str) -> anyhow::Result<()> {
    // One `memory` row, which a replay re-applies with the cascade; or, when a legal hold
    // kept a dependent, a `record` row for each id that went, re-applied exactly. So too where the
    // record itself had gone earlier: what led from it to them may have gone with that deletion,
    // and a cascade from one of them would take what this one left. The record has its row there as
    // well: its queued promotions went, and a replay finds them by its id (TR-WF-03).
    let at = now();
    if kept_held || !gone.contains(&id) {
        for g in Some(&id).filter(|id| !gone.contains(id)).into_iter().chain(gone) {
            exec(
                c,
                "INSERT INTO mh_deletion_ledger (at, tenant, subject, memory_id, scope, actor) VALUES (?1, ?2, ?3, ?4, 'record', ?5)",
                params![at, tenant, subject, g.to_string(), actor],
            )?;
        }
    } else {
        exec(
            c,
            "INSERT INTO mh_deletion_ledger (at, tenant, subject, memory_id, scope, actor) VALUES (?1, ?2, ?3, ?4, 'memory', ?5)",
            params![at, tenant, subject, id.to_string(), actor],
        )?;
    }
    Ok(())
}

/// What `delete_with` removed.
pub(crate) struct Gone {
    pub subject: String,
    /// The ids that went: the record, if it was still there, and its dependents.
    pub ids: Vec<Uuid>,
    /// A dependent stayed because a legal hold matches it, or one that was kept below an earlier record
    /// with this id was not followed: a replay re-applies what went record by record.
    pub kept_held: bool,
    /// How many of them count for the deletion request it was made for; 0 without one.
    pub counted: u64,
}

impl SqliteStore {
    /// Insert records with every column; `skip_existing` ignores ids already present. Returns
    /// the ids inserted.
    pub(crate) fn write_rows(&self, c: &Connection, rows: &[WriteRow<'_>], skip_existing: bool) -> anyhow::Result<Vec<Uuid>> {
        let ident = self.ident();
        let sql = format!(
            "INSERT INTO mh_memory (id, tenant, subject, stok, kind, status, content, content_hash, embedding, embedding_alt, embedding_bits, embedding_alt_bits, \
             alt_hash, embedder, embedder_config, session_id, turn_ref, occurred_at, valid_from, valid_to, expires_at, supersedes, superseded_by, labels, tags, \
             scope_org, scope_team, scope_agent, scope_user, scope_session, source, confidence, prov_agent, prov_user, policy_version, request_key, extractor, \
             extractor_config, metadata, created_at, updated_at, language, stale_since) VALUES ({}){}",
            (1..=43).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", "),
            if skip_existing { " ON CONFLICT (id) DO NOTHING" } else { "" }
        );
        // Under the write lock: a process still on the identity of before a re-embedding writes
        // no vector of the old size or prefix beside the new ones.
        if rows.iter().any(|w| w.embedding.is_some() || w.alt.is_some()) {
            self.ensure_current(c)?;
        }
        let mut inserted = vec![];
        for w in rows {
            let r = w.r;
            // The vector column of Postgres has one size; here the store checks it.
            if let Some(dim) = ident.as_ref().map(|i| i.dim) {
                for v in [w.embedding, w.alt].into_iter().flatten() {
                    anyhow::ensure!(v.len() == dim, "expected {dim} dimensions, not {}", v.len());
                }
            }
            let has_vec = w.embedding.is_some();
            let id = r.id.to_string();
            let n = exec(
                c,
                &sql,
                params![
                    id,
                    r.tenant,
                    r.subject,
                    crate::subject_token(&r.tenant, &r.subject),
                    r.kind.as_str(),
                    r.status.as_str(),
                    r.content,
                    r.content_hash,
                    w.embedding.map(to_half),
                    w.alt.map(to_half),
                    w.embedding.map(to_bits),
                    w.alt.map(to_bits),
                    w.alt.and(r.alt_hash.clone()),
                    ident.as_ref().filter(|_| has_vec).map(|i| i.embedder.clone()),
                    ident.as_ref().filter(|_| has_vec).map(|i| i.config.clone()),
                    r.session_id,
                    r.turn_ref,
                    r.occurred_at.map(us),
                    us(r.valid_from),
                    r.valid_to.map(us),
                    r.expires_at.map(us),
                    r.supersedes.map(|u| u.to_string()),
                    r.superseded_by.map(|u| u.to_string()),
                    json(&r.labels)?,
                    json(&r.tags)?,
                    r.scope.org,
                    r.scope.team,
                    r.scope.agent,
                    r.scope.user,
                    r.scope.session,
                    r.source,
                    r.confidence as f64,
                    r.provenance.agent,
                    r.provenance.user,
                    r.provenance.policy_version,
                    r.provenance.request_key,
                    r.provenance.extractor,
                    r.provenance.extractor_config,
                    r.metadata.to_string(),
                    us(r.created_at),
                    us(r.updated_at),
                    r.language,
                    // An imported record is as stale as its references say (TPL-04).
                    r.code_refs.iter().filter_map(|c| c.stale_since).min().map(us)
                ],
            )
            .map_err(|e| self.explain(c, e))?;
            if n == 0 {
                continue;
            }
            if let Some(st) = &r.structured {
                exec(
                    c,
                    "INSERT INTO mh_structured (memory_id, tenant, subject, record_type, attrs) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![id, r.tenant, r.subject, st.record_type, st.attrs.to_string()],
                )?;
            }
            for code in &r.code_refs {
                exec(
                    c,
                    "INSERT INTO mh_code_ref (memory_id, tenant, subject, path, blob_hash, stale_since, seen_hash) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![id, r.tenant, r.subject, code.path, code.blob_hash, code.stale_since.map(us), code.seen_hash],
                )?;
            }
            index_sources(c, &r.tenant, &id, &r.metadata)?;
            crate::consolidation::link(c, r)?;
            inserted.push(r.id);
        }
        Ok(inserted)
    }

    /// The keys the vector of a record's text may be cached under: the key of its content,
    /// and, for a round with a long reply (`metadata.vector_chars`), the key of the part its
    /// vector was made from, which is the one the write pipeline, an import and a
    /// re-embedding cache it under. The part is cut by the function that cut it then.
    pub(crate) fn vector_keys(&self, content: &str, metadata: &str) -> Vec<String> {
        let metadata = value(metadata).unwrap_or_default();
        std::iter::once(content).chain(memhouse_core::engine::cut_vector_part(content, &metadata)).map(|t| self.cache_hash(t)).collect()
    }

    /// Drop the cached vectors of these records (their content and metadata) and
    /// second-vector keys, under every model (every representation goes, TR-WF-01).
    pub(crate) fn purge_vectors<'a>(
        &self,
        c: &Connection,
        records: impl IntoIterator<Item = (&'a str, &'a str)>,
        alt_hashes: impl IntoIterator<Item = &'a str>,
    ) -> anyhow::Result<()> {
        for hash in records.into_iter().flat_map(|(content, metadata)| self.vector_keys(content, metadata)).chain(alt_hashes.into_iter().map(String::from)) {
            exec(c, "DELETE FROM mh_embed_cache WHERE hash = ?1", [hash])?;
        }
        Ok(())
    }

    /// Delete the records that name any of `sources` in their metadata, with their cached
    /// vectors: derived facts (`source_ids`) when `facts`, and promotions (`promoted_from`)
    /// when `promotions`. Returns the ids deleted, and how many count for the request `step`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn delete_dependents(
        &self,
        c: &Connection,
        tenant: &str,
        sources: &[Uuid],
        below: Below,
        respect_holds: bool,
        step: Option<&DeletionStep<'_>>,
    ) -> anyhow::Result<(Vec<Uuid>, Vec<Uuid>)> {
        // With `respect_holds`, a dependent an active legal hold matches stays (GOV-09).
        let found = rows(
            c,
            &format!(
                "SELECT m.id, m.content, m.alt_hash, m.metadata FROM mh_memory m WHERE m.tenant = ?1 AND {BELOW_SQL} AND (NOT ?6 OR NOT {})",
                memhouse_core::governance::HELD_SQL
            ),
            params![tenant, ids_json(sources), below.facts, below.promotions, below.kept, respect_holds],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?)),
        )?;
        let mut ids = Vec::with_capacity(found.len());
        let mut owed = vec![];
        hand_on(c, tenant, &serde_json::Value::from(found.iter().map(|f| f.0.clone()).collect::<Vec<_>>()).to_string(), step.map(|s| s.request))?;
        for (id, content, alt_hash, metadata) in &found {
            if counts_for(c, tenant, id, step)? {
                owed.push(uuid_of(id)?);
            }
            exec(c, "DELETE FROM mh_memory WHERE tenant = ?1 AND id = ?2", [tenant, id.as_str()])?;
            // Both cached vectors, as a direct deletion drops them.
            self.purge_vectors(c, [(content.as_str(), metadata.as_str())], alt_hash.as_deref())?;
            ids.push(uuid_of(id)?);
        }
        Ok((ids, owed))
    }

    /// Delete one record with everything derived from it (see `Store::delete`), inside the
    /// caller's transaction and without the ledger row. `promotions` also removes what was
    /// promoted from it (a deletion does, retention does not). With `respect_holds` a record
    /// under a legal hold stays, and so does a held dependent (GOV-09); a record that is gone
    /// already still has its remaining dependents removed (a deletion a hold interrupted is
    /// finished this way). Returns the record's subject and how many records went.
    pub(crate) fn delete_in(&self, c: &Connection, tenant: &str, id: Uuid, promotions: bool, respect_holds: bool) -> anyhow::Result<Option<(String, u64)>> {
        Ok(self.delete_with(c, tenant, id, promotions, respect_holds, None, true)?.map(|g| (g.subject, g.ids.len() as u64)))
    }

    /// The records that name any of `sources` and are under a legal hold (and so stay when
    /// they are deleted with regard to holds).
    fn held_dependents(&self, c: &Connection, tenant: &str, sources: &[Uuid], below: Below) -> anyhow::Result<Vec<Uuid>> {
        rows(
            c,
            &format!("SELECT m.id FROM mh_memory m WHERE m.tenant = ?1 AND {BELOW_SQL} AND {}", memhouse_core::governance::HELD_SQL),
            params![tenant, ids_json(sources), below.facts, below.promotions, below.kept],
            |r| Ok(r.get::<_, String>(0)?),
        )?
        .iter()
        .map(|i| uuid_of(i))
        .collect()
    }

    /// Delete exactly one record and nothing it led to: how a ledger row of scope `record`
    /// (or `record-reset`, which leaves the caches) is re-applied. Such rows are written where
    /// a deletion's cascade was cut short by a legal hold, so a replay must not run the cascade
    /// again and take what the hold kept.
    pub(crate) fn delete_exact_in(&self, c: &Connection, tenant: &str, id: Uuid, purge_cache: bool) -> anyhow::Result<u64> {
        let ids = id.to_string();
        let row = first(c, "SELECT subject, content, alt_hash, metadata FROM mh_memory WHERE tenant = ?1 AND id = ?2", params![tenant, ids], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?))
        })?;
        let Some((subject, content, alt_hash, metadata)) = row else { return Ok(0) };
        hand_on(c, tenant, &ids_json(&[id]), None)?;
        exec(c, "DELETE FROM mh_memory WHERE tenant = ?1 AND id = ?2", [tenant, ids.as_str()])?;
        if purge_cache {
            self.purge_vectors(c, [(content.as_str(), metadata.as_str())], alt_hash.as_deref())?;
        }
        // The jobs that read it go on both paths, as they did when the record was deleted; a
        // reset leaves their cached answers, like the vectors.
        spare_waiting(c, tenant, &ids_json(&[id]))?;
        let jobs = rows(
            c,
            "SELECT j.id, j.cache_key FROM mh_enrich_job j WHERE j.tenant = ?1 AND j.subject = ?2 AND EXISTS (SELECT 1 FROM json_each(j.round_ids) WHERE value = ?3)",
            [tenant, subject.as_str(), ids.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        drop_jobs(c, &jobs, purge_cache)?;
        Ok(1)
    }

    /// `delete_in`, saying which ids went and whether a held dependent stayed. For a deletion
    /// request (`step`, G39) it says how many of them count for it, and notes under it what a
    /// hold kept below them.
    /// `by_id` says that the forget names the record (see `Below::kept`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn delete_with(
        &self,
        c: &Connection,
        tenant: &str,
        id: Uuid,
        promotions: bool,
        respect_holds: bool,
        step: Option<&DeletionStep<'_>>,
        by_id: bool,
    ) -> anyhow::Result<Option<Gone>> {
        let ids = id.to_string();
        let row = first(
            c,
            &format!("SELECT m.subject, m.content, m.alt_hash, {}, m.metadata FROM mh_memory m WHERE m.tenant = ?1 AND m.id = ?2", memhouse_core::governance::HELD_SQL),
            params![tenant, ids],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, bool>(3)?, r.get::<_, String>(4)?)),
        )?;
        let mut gone = vec![];
        let mut counted = 0;
        let mut subject = None;
        match row {
            Some((_, _, _, true, _)) if respect_holds => return Ok(None),
            Some((s, content, alt_hash, _, metadata)) => {
                if promotions {
                    // Only a replay of the ledger passes the holds by.
                    crate::consolidation::forgotten(c, tenant, id, !respect_holds)?;
                }
                counted += counts_for(c, tenant, &ids, step)? as u64;
                hand_on(c, tenant, &ids_json(&[id]), step.map(|s| s.request))?;
                exec(c, "DELETE FROM mh_memory WHERE tenant = ?1 AND id = ?2", [tenant, ids.as_str()])?;
                // Also drop the cached embeddings of this content (every representation goes, TR-WF-01).
                self.purge_vectors(c, [(content.as_str(), metadata.as_str())], alt_hash.as_deref())?;
                gone.push(id);
                subject = Some(s);
            }
            None => {}
        }
        // Facts derived from this record and records promoted from it (MEM-05) go with it, and
        // so does everything promoted from those in turn (a note promoted to a fact, the fact to
        // a procedure), with their cached vectors.
        let first_step = Below { facts: true, promotions, kept: by_id && promotions };
        let further = Below { facts: false, promotions: true, kept: false };
        // One that the request asked for itself, and that goes here as a promotion of another, is followed
        // like this one, with its facts: once it has gone, nothing else leads to them.
        let of_owed = Below { facts: true, ..further };
        let mut past_promotions = false;
        if subject.is_none() {
            subject = first(
                c,
                &format!("SELECT m.subject FROM mh_memory m WHERE m.tenant = ?1 AND {BELOW_SQL} LIMIT 1"),
                params![tenant, ids_json(&[id]), first_step.facts, first_step.promotions, first_step.kept],
                |r| Ok(r.get::<_, String>(0)?),
            )?;
        }
        let Some(subject) = subject else { return Ok(None) };
        let mut held = if respect_holds { self.held_dependents(c, tenant, &[id], first_step)? } else { vec![] };
        let mut kept: std::collections::BTreeSet<Uuid> = held.iter().copied().collect();
        let (mut level, mut owed) = self.delete_dependents(c, tenant, &[id], first_step, respect_holds, step)?;
        counted += owed.len() as u64;
        let mut seen: std::collections::HashSet<Uuid> = std::collections::HashSet::from([id]);
        loop {
            gone.extend(level.iter().copied());
            // What is followed further: what went, and what a hold kept. A hold on a record
            // is not a hold on what was promoted from it, so the walk goes on below a held
            // record while the record itself stays.
            let frontier: Vec<Uuid> = level.iter().chain(held.iter()).copied().filter(|u| seen.insert(*u)).collect();
            if frontier.is_empty() || !promotions {
                break;
            }
            let (asked, rest): (Vec<Uuid>, Vec<Uuid>) = frontier.into_iter().partition(|u| owed.contains(u));
            held = vec![];
            for (from, below) in [(&asked, of_owed), (&rest, further)] {
                if respect_holds && !from.is_empty() {
                    held.extend(self.held_dependents(c, tenant, from, below)?);
                }
            }
            // A record a hold keeps further down may lose its parents here, and with them
            // every link that leads to it from this record. It is linked to this record
            // itself, so that the deletion reaches it once its hold is released (GOV-09).
            kept.extend(held.iter().copied());
            (level, owed) = (vec![], vec![]);
            for (from, below) in [(&asked, of_owed), (&rest, further)] {
                if from.is_empty() {
                    continue;
                }
                let (next, of_these) = self.delete_dependents(c, tenant, from, below, respect_holds, step)?;
                past_promotions |= below.facts && !next.is_empty();
                level.extend(next);
                owed.extend(of_these);
            }
            counted += owed.len() as u64;
        }
        // Also those that name this record themselves: what is promoted from one of them later has no
        // other way to it (`inherit_notes`).
        for below in &kept {
            // Found by its links just now, so there is nothing left to decide.
            exec(c, "DELETE FROM mh_deletion_kept WHERE root_id = ?1 AND memory_id = ?2 AND undecided <> 0", params![ids, below.to_string()])?;
            exec(c, "INSERT OR IGNORE INTO mh_deletion_kept (tenant, root_id, memory_id) VALUES (?1, ?2, ?3)", params![tenant, ids, below.to_string()])?;
        }
        if let Some(step) = step {
            // By any forget, not only one by id: what a hold keeps here may match the request
            // by no field of its own, and with this record goes what led to it (GOV-09). Also when
            // nothing goes this time: an earlier version erased the record and noted nothing.
            for below in &kept {
                note(
                    c,
                    tenant,
                    "INSERT OR IGNORE INTO mh_deletion_pending (tenant, request_id, memory_id, root_id, noted_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![tenant, step.request.to_string(), below.to_string(), ids, now()],
                )?;
            }
        }
        if gone.is_empty() {
            return Ok(None);
        }
        if step.is_some_and(|s| s.scope == ForgetScope::Record) {
            counted = 1;
        }
        if promotions {
            // Promotions of this record, or of anything that went with it, that are still queued
            // (or set aside with their payload): gone with it on every erasure path.
            crate::intake::drop_promotions_of(c, tenant, &std::iter::once(id).chain(gone.iter().copied()).collect())?;
        }
        // The session jobs that read it or anything that went with it (a promotion may itself
        // be a round a job read), and the cached extraction of each.
        let read: Vec<Uuid> = std::iter::once(id).chain(gone.iter().copied().filter(|g| *g != id)).collect();
        spare_waiting(c, tenant, &ids_json(&read))?;
        let jobs = rows(
            c,
            "SELECT j.id, j.cache_key FROM mh_enrich_job j WHERE j.tenant = ?1 AND EXISTS (SELECT 1 FROM json_each(j.round_ids) WHERE value IN (SELECT value FROM json_each(?2)))",
            [tenant, ids_json(&read).as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        drop_jobs(c, &jobs, true)?;
        // A replay of the ledger could not tell either: it re-applies this one record by record.
        let not_followed = !by_id && first(c, "SELECT 1 FROM mh_deletion_kept WHERE tenant = ?1 AND root_id = ?2", [tenant, ids.as_str()], |_| Ok(()))?.is_some();
        Ok(Some(Gone { subject, ids: gone, kept_held: !kept.is_empty() || not_followed || past_promotions, counted }))
    }

    /// Erase a subject (see `Store::delete_subject`), inside the caller's transaction. Records
    /// an active legal hold matches stay (GOV-09), and with them the subject's links,
    /// remembered responses, recall explanations and queued writes; the ledger then names what
    /// went record by record, and the subject's own row is written when the erasure completes.
    pub(crate) fn delete_subject_in(&self, c: &Connection, tenant: &str, subject: &str, actor: &str, purge_cache: bool) -> anyhow::Result<u64> {
        let held_sql = memhouse_core::governance::HELD_SQL;
        let held: i64 =
            first(c, &format!("SELECT count(*) FROM mh_memory m WHERE m.tenant = ?1 AND m.subject = ?2 AND {held_sql}"), params![tenant, subject], |r| Ok(r.get(0)?))?.unwrap_or(0);
        if held > 0 {
            let free = rows(
                c,
                &format!("SELECT m.id, m.content, m.alt_hash, m.metadata FROM mh_memory m WHERE m.tenant = ?1 AND m.subject = ?2 AND NOT {held_sql}"),
                params![tenant, subject],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?)),
            )?;
            if purge_cache {
                self.purge_vectors(c, free.iter().map(|f| (f.1.as_str(), f.3.as_str())), free.iter().filter_map(|f| f.2.as_deref()))?;
            }
            let at = now();
            let id_list = serde_json::Value::from(free.iter().map(|f| f.0.clone()).collect::<Vec<_>>()).to_string();
            hand_on(c, tenant, &id_list, None)?;
            for (id, ..) in &free {
                exec(c, "DELETE FROM mh_memory WHERE tenant = ?1 AND id = ?2", [tenant, id.as_str()])?;
                exec(
                    c,
                    // `record` rows are re-applied exactly, without the cascade of a single
                    // forget; `record-reset` ones leave the caches, as the reset itself did.
                    "INSERT INTO mh_deletion_ledger (at, tenant, subject, memory_id, scope, actor) VALUES (?1, ?2, ?3, ?4, ?6, ?5)",
                    params![at, tenant, subject, id, actor, if purge_cache { "record" } else { "record-reset" }],
                )?;
            }
            spare_waiting(c, tenant, id_list.as_str())?;
            let jobs = rows(
                c,
                "SELECT j.id, j.cache_key FROM mh_enrich_job j WHERE j.tenant = ?1 AND j.subject = ?2 \
                 AND EXISTS (SELECT 1 FROM json_each(j.round_ids) WHERE value IN (SELECT value FROM json_each(?3)))",
                [tenant, subject, id_list.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            drop_jobs(c, &jobs, purge_cache)?;
            return Ok(free.len() as u64);
        }
        let n = self.erase_subject(c, tenant, subject, purge_cache)?;
        exec(
            c,
            "INSERT INTO mh_deletion_ledger (at, tenant, subject, scope, actor) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![now(), tenant, subject, if purge_cache { "subject" } else { "subject-reset" }, actor],
        )?;
        Ok(n)
    }

    /// Everything held about a subject, without the ledger row. Also how an erasure is applied
    /// again after a restore: it was made after the snapshot, so all the snapshot holds of the
    /// subject goes, whatever time a record carries.
    pub(crate) fn erase_subject(&self, c: &Connection, tenant: &str, subject: &str, purge_cache: bool) -> anyhow::Result<u64> {
        // Queued writes first: nothing lands after an erasure.
        exec(c, "DELETE FROM mh_intake WHERE tenant = ?1 AND subject = ?2", params![tenant, subject])?;
        if purge_cache {
            let held = rows(c, "SELECT content, alt_hash, metadata FROM mh_memory WHERE tenant = ?1 AND subject = ?2", params![tenant, subject], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?))
            })?;
            self.purge_vectors(c, held.iter().map(|(t, _, m)| (t.as_str(), m.as_str())), held.iter().filter_map(|(_, h, _)| h.as_deref()))?;
        }
        let going = rows(c, "SELECT id FROM mh_memory WHERE tenant = ?1 AND subject = ?2", params![tenant, subject], |r| Ok(r.get::<_, String>(0)?))?;
        hand_on(c, tenant, &serde_json::Value::from(going).to_string(), None)?;
        let n = exec(c, "DELETE FROM mh_memory WHERE tenant = ?1 AND subject = ?2", params![tenant, subject])?;
        // Links held by the subject and links to it from others, and remembered responses.
        exec(c, "DELETE FROM mh_link WHERE tenant = ?1 AND (subject = ?2 OR linked_subject = ?2)", params![tenant, subject])?;
        exec(c, "DELETE FROM mh_request_key WHERE tenant = ?1 AND subject = ?2", params![tenant, subject])?;
        exec(c, "DELETE FROM mh_recall WHERE tenant = ?1 AND subject = ?2", params![tenant, subject])?;
        let jobs = rows(c, "SELECT id, cache_key FROM mh_enrich_job WHERE tenant = ?1 AND subject = ?2", params![tenant, subject], |r| Ok((r.get(0)?, r.get(1)?)))?;
        drop_jobs(c, &jobs, purge_cache)?;
        Ok(n)
    }

    /// Everything of a tenant (see `Store::erase_tenant`), without the tenant's ledger row.
    /// With `ledger_actor` each subject gets its own ledger row, as an erasure writes them,
    /// and what a legal hold keeps stays (GOV-09): the tenant's queue, links and the rest then
    /// stay with it. Returns the records removed and whether the tenant is erased completely.
    pub(crate) fn erase_tenant_in(&self, c: &Connection, tenant: &str, ledger_actor: Option<&str>) -> anyhow::Result<(u64, bool)> {
        let held = ledger_actor.is_some()
            && first(c, "SELECT count(*) FROM mh_legal_hold WHERE tenant = ?1 AND released_at IS NULL", [tenant], |r| Ok(r.get::<_, i64>(0)?))?.unwrap_or(0) > 0;
        if !held {
            exec(c, "DELETE FROM mh_intake WHERE tenant = ?1", params![tenant])?;
        }
        // Every subject, in any state (`subjects` lists only those with committed records).
        let subjects = rows(c, "SELECT DISTINCT subject FROM mh_memory WHERE tenant = ?1", [tenant], |r| Ok(r.get::<_, String>(0)?))?;
        let mut total = 0;
        for s in subjects {
            total += match ledger_actor {
                Some(actor) => self.delete_subject_in(c, tenant, &s, actor, true)?,
                None => self.erase_subject(c, tenant, &s, true)?,
            };
        }
        if held && first(c, "SELECT count(*) FROM mh_memory WHERE tenant = ?1", [tenant], |r| Ok(r.get::<_, i64>(0)?))?.unwrap_or(0) > 0 {
            return Ok((total, false));
        }
        // What is left without a record: links, remembered responses, queued jobs and writes.
        // (A provider left behind would pull the tenant's data in again at its next sync.)
        for table in [
            "mh_intake",
            "mh_link",
            "mh_grant",
            "mh_relationship",
            "mh_eval_suite",
            "mh_eval_run",
            "mh_request_key",
            "mh_recall",
            "mh_session",
            "mh_external_id",
            "mh_provider",
            "mh_template_install",
            // The usage meter and the budget (G25): numbers of the tenant, no content.
            "mh_usage",
            "mh_usage_storage",
            "mh_budget_reservation",
            "mh_budget_period",
            "mh_tenant_budget",
            "mh_consolidation",
            // Notes of what a hold kept below an erased record: none is left to reach.
            "mh_deletion_pending",
            "mh_deletion_kept",
        ] {
            exec(c, &format!("DELETE FROM {table} WHERE tenant = ?1"), [tenant])?;
        }
        let jobs = rows(c, "SELECT id, cache_key FROM mh_enrich_job WHERE tenant = ?1", params![tenant], |r| Ok((r.get(0)?, r.get(1)?)))?;
        drop_jobs(c, &jobs, true)?;
        // The marks of its users' erasures (`recalls_delete`): the tenant's own is in the ledger. A
        // hash follows the prefix, so that a tenant whose name goes on after a dot keeps its marks.
        exec(c, "DELETE FROM mh_meta WHERE substr(key, 1, length(?1)) = ?1 AND length(key) = length(?1) + 64", [format!("state.recalls.erased.{tenant}.")])?;
        Ok((total, true))
    }
}

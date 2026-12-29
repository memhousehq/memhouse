// SPDX-License-Identifier: Apache-2.0
//! The Governance II checks (roadmap G22) that work on a database as an operator does: a
//! restore, a direct connection, partitions, anchors, the SIEM export, the evidence bundle and
//! the detection set. See `gov2_checks` for the list.

use crate::gov2_checks::{chain_of_matches, derived, engine_on, events, forget_matches, ids_of, only_postgres, raw, record, remember, same, template, words, DIM, ID, LINK_FORMS};
use crate::governance::Scratch;
use crate::scratch::{open_store_with, Sql};
use chrono::Utc;
use memhouse_core::config::RedactAction;
use memhouse_core::governance::*;
use memhouse_core::types::*;
use memhouse_core::Engine;
use memhouse_server::governance as ops;
use memhouse_store_postgres::PgOptions;
use rand::{Rng, RngExt, SeedableRng};
use serde_json::json;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

type Outcome = anyhow::Result<(bool, String, String)>;
const T: &str = "default";

fn verdict(problems: Vec<String>, value: String, ok: &str) -> Outcome {
    Ok((problems.is_empty(), value, if problems.is_empty() { ok.to_string() } else { problems.join("; ") }))
}

/// A directory of the check's own, removed when the value is dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> anyhow::Result<TempDir> {
        let dir = std::env::temp_dir().join(format!("memhouse-gov-{name}-{}", Uuid::now_v7().simple()));
        memhouse_store_sqlite::private_dir(&dir)?;
        Ok(TempDir(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// TR-WF-03: a backup is taken, deletions follow, the backup is restored.
pub(crate) async fn restore_replay(base: &Engine) -> Outcome {
    let live = Scratch::create(base, "g22live").await?;
    let mut backup = None;
    let result = restore_scenario(base, &live, &mut backup).await;
    // Both are dropped, whatever the first drop returns.
    let dropped_backup = match backup {
        Some(b) => b.drop().await,
        None => Ok(()),
    };
    crate::gov2_checks::with_cleanup(result, [dropped_backup, live.drop().await])
}

async fn restore_scenario(base: &Engine, live: &Scratch, backup: &mut Option<Scratch>) -> Outcome {
    let home = TempDir::new("restore-home")?;
    let mut problems = vec![];
    let e = engine_on(base, &live.url, PgOptions::default(), |_| {}).await?;
    let t = template(&e).await?;
    let (keep, erase, rounds) = ("rs:keep", "rs:erase", "rs:rounds");
    let rows = vec![
        record(&t, keep, MemoryKind::Semantic, words("rs", 0), 0, |_| {}),
        record(&t, keep, MemoryKind::Semantic, words("rs", 1), 0, |_| {}),
        record(&t, keep, MemoryKind::Semantic, words("rs", 2), 0, |_| {}),
        record(&t, erase, MemoryKind::Semantic, words("rs", 3), 0, |_| {}),
        record(&t, erase, MemoryKind::Semantic, words("rs", 4), 0, |_| {}),
        record(&t, rounds, MemoryKind::Episodic, words("rs", 5), 3, |_| {}),
        record(&t, rounds, MemoryKind::Episodic, words("rs", 6), 3, |_| {}),
    ];
    let (stays, deleted_later, deleted_before) = (rows[0].memory.id, rows[1].memory.id, rows[2].memory.id);
    let fact = derived(&t, rounds, rows[5].memory.id, words("rs", 7));
    e.store.insert(&rows).await?;
    e.store.insert(&[fact]).await?;
    // Two matches of one request, one promoted from the other, and a fact of the second: for each form of its link.
    let chain = |n: usize| format!("rs:chain-{n}");
    let mut chains = vec![];
    for n in 0..LINK_FORMS.len() {
        let rows = chain_of_matches(&t, &chain(n), n);
        chains.push([rows[0].memory.id, rows[1].memory.id]);
        e.store.insert(&rows).await?;
    }
    // A deletion the backup already knows.
    e.forget(None, deleted_before, Some("dpo".into())).await?;
    e.instance_id().await?;

    // The backup: the database as it is now.
    *backup = Some(live.copy("bk").await?);
    let backup = backup.as_ref().expect("made");

    // After the backup: a record is deleted, a subject erased, rounds purged by retention.
    e.forget_by(ForgetRequest { id: Some(deleted_later), actor: Some("dpo".into()), ..Default::default() }).await?;
    e.forget_by(ForgetRequest { subject: Some(erase.into()), actor: Some("dpo".into()), ..Default::default() }).await?;
    let purged = e.store.purge(T, &PurgeSpec::older_than(MemoryKind::Episodic, 1)).await?.records;
    if purged != 3 || !ids_of(&e, rounds).await?.is_empty() || !ids_of(&e, erase).await?.is_empty() {
        problems.push(format!("the deletions on the live database did not take: {purged} purged (3 expected)"));
    }
    for (n, matches) in chains.into_iter().enumerate() {
        forget_matches(&e, &chain(n), matches).await?;
        let left = ids_of(&e, &chain(n)).await?.len();
        if left != 0 {
            problems.push(format!("a forget of two matches, one promoted from the other (link form {n}), left {left} records on the live database"));
        }
    }
    let ledger = e.store.ledger_export().await?;
    // What the installation last served, kept outside the database.
    ops::record_watermark(e.store.as_ref(), &home.0).await?;
    if ops::guard(e.store.as_ref(), &home.0).await? != ops::Guard::Ok {
        problems.push("the restore guard refuses the database it has just recorded".into());
    }

    // The restore: the backup takes the place of the database.
    let r = engine_on(base, &backup.url, PgOptions::default(), |_| {}).await?;
    let guard = ops::guard(r.store.as_ref(), &home.0).await?;
    if !matches!(guard, ops::Guard::Restored { .. }) {
        problems.push(format!("the restore guard does not refuse the restored database: {guard:?}"));
    }
    let known_before = r.store.ledger_export().await?.len() as u64;
    let back = (r.store.get(T, deleted_later).await?.is_some(), ids_of(&r, erase).await?.len(), ids_of(&r, rounds).await?.len());
    if back != (true, 2, 3) {
        problems.push(format!("the backup does not hold what was deleted after it was taken (record, erased subject, rounds with their fact): {back:?}"));
    }
    let rep = r.store.ledger_apply(&ledger, "cli", T, json!({ "ledger_given": true })).await?;
    let after = (
        r.store.get(T, deleted_later).await?.is_some(),
        ids_of(&r, erase).await?.len(),
        ids_of(&r, rounds).await?.len(),
        r.store.get(T, stays).await?.is_some(),
        r.store.get(T, deleted_before).await?.is_some(),
    );
    if after != (false, 0, 0, true, false) {
        problems.push(format!("after the replay (deleted record back, erased subject, rounds, an untouched record kept, a record deleted before the backup): {after:?}"));
    }
    for n in 0..LINK_FORMS.len() {
        let left = ids_of(&r, &chain(n)).await?.len();
        if left != 0 {
            problems.push(format!("the replay of a forget of two matches, one promoted from the other, left {left} of the 3 records (link form {n})"));
        }
    }
    let given = ledger.len() as u64;
    if rep.given != given || rep.known != known_before || rep.applied != given - known_before || rep.records_removed != 15 {
        problems.push(format!("the replay reports {rep:?}; {given} rows given, {known_before} known to the backup, 15 records to remove"));
    }
    let again = r.store.ledger_apply(&ledger, "cli", T, json!({ "ledger_given": true })).await?;
    if again.applied != 0 || again.records_removed != 0 {
        problems.push(format!("a second replay applied {} rows and removed {} records", again.applied, again.records_removed));
    }
    let (n, broken) = r.store.audit_verify().await?;
    let (restores, reapplied) = (events(&r, "backup.restore").await?.len(), events(&r, "deletion.reapply").await?.len());
    if broken.is_some() || restores != 2 || reapplied != 4 {
        problems.push(format!("the restored audit chain: broken at {broken:?} of {n}; {restores} backup.restore events (2 expected), {reapplied} deletion.reapply events (4: a record, a subject, the retention rows, the rows of exact records)"));
    }
    // An unknown kind of deletion is refused whole, not skipped.
    let unknown = LedgerEntry { at: Utc::now(), tenant: T.into(), subject: None, memory_id: None, scope: "galaxy".into(), actor: "x".into(), detail: None };
    if r.store.ledger_apply(&[unknown], "cli", T, json!({})).await.is_ok() {
        problems.push("a ledger row of an unknown kind was accepted".into());
    }
    // Once the ledger is re-applied the database is recorded as fit to serve.
    ops::record_watermark(r.store.as_ref(), &home.0).await?;
    if ops::guard(r.store.as_ref(), &home.0).await? != ops::Guard::Ok {
        problems.push("the restore guard still refuses the database after the replay".into());
    }
    verdict(
        problems,
        format!("{given} ledger rows, {} known to the backup → {} re-applied, {} records removed; 0 on the second replay", rep.known, rep.applied, rep.records_removed),
        "the restored database is refused until the ledger is re-applied; the deleted record, the erased subject and the purged rounds with their fact are gone again; the audit chain verifies",
    )
}

/// TR-WF-03 for what is not a plain erasure of a stored record: deletions a legal hold delays, and
/// records that were only queued.
pub(crate) async fn restore_keeps_erasures(base: &Engine) -> Outcome {
    let live = Scratch::create(base, "g39live").await?;
    let mut backup = None;
    let result = delayed_restore_scenario(base, &live, &mut backup).await;
    let dropped_backup = match backup {
        Some(b) => b.drop().await,
        None => Ok(()),
    };
    crate::gov2_checks::with_cleanup(result, [dropped_backup, live.drop().await])
}

/// A write as it waits in the queue: nothing of it is stored yet.
fn queued(t: &Memory, subject: &str, source: &str, content: String) -> memhouse_core::intake::Proposal {
    let row = record(t, subject, MemoryKind::Semantic, content, 0, |m| m.source = source.into());
    memhouse_core::intake::Proposal {
        id: Uuid::now_v7(),
        tenant: T.into(),
        subject: subject.into(),
        actor: "bench".into(),
        user: None,
        source: source.into(),
        op: memhouse_core::intake::Op::Remember,
        entry: memhouse_core::intake::Entry::Commit,
        records: vec![memhouse_core::intake::PendingRecord {
            content_hash: row.content_hash,
            memory: row.memory,
            redactions: vec![],
            focus: None,
            structured: None,
            code_refs: vec![],
            refs_inherited: false,
            refs_from: None,
            chars: None,
        }],
        session_id: None,
        enqueued_at: Utc::now(),
    }
}

async fn delayed_restore_scenario(base: &Engine, live: &Scratch, backup: &mut Option<Scratch>) -> Outcome {
    let mut problems = vec![];
    let e = engine_on(base, &live.url, PgOptions::default(), |_| {}).await?;
    let t = template(&e).await?;
    let from = |id: Uuid| json!({ "promoted_from": [id.to_string()] });
    // Two chains of promotions, each with its last record under a matter of its own.
    let chain = |n: usize, subject: &str| {
        let top = record(&t, subject, MemoryKind::Episodic, words("dr", n), 0, |m| m.source = format!("dr-import-{n}"));
        let mid = record(&t, subject, MemoryKind::Semantic, words("dr", n + 1), 0, |m| m.metadata = from(top.memory.id));
        let low = record(&t, subject, MemoryKind::Procedural, words("dr", n + 2), 0, |m| (m.source, m.metadata) = (format!("dr-matter-{n}"), from(mid.memory.id)));
        [top, mid, low]
    };
    let (open, closed) = (chain(0, "dr:open"), chain(10, "dr:closed"));
    let ids = |c: &[NewMemory; 3]| [c[0].memory.id, c[1].memory.id, c[2].memory.id];
    let ([_, _, open_low], [closed_top, ..]) = (ids(&open), ids(&closed));
    e.store.insert(&open).await?;
    e.store.insert(&closed).await?;
    // The same in a tenant that has no other deletion.
    let (late, cut, handed) = ("dr-late", "dr-cut", "dr-handed");
    let chain_of = |tenant: &str, n: usize| {
        chain(n, "dr:alone").map(|mut m| {
            m.memory.tenant = tenant.into();
            m
        })
    };
    let (of_late, of_cut, of_handed) = (chain_of(late, 20), chain_of(cut, 30), chain_of(handed, 40));
    for c in [&of_late, &of_cut, &of_handed] {
        e.store.insert(c).await?;
    }
    let by_id = queued(&t, "dr:queue", "dr-app", words("dr-queued", 0));
    let by_source = queued(&t, "dr:queue", "dr-queue-import", words("dr-queued", 1));
    let by_subject = queued(&t, "dr:queue-subject", "dr-app", words("dr-queued", 2));
    let mut by_user = queued(&t, "dr:queue", "dr-app", words("dr-queued", 3));
    by_user.user = Some("dr-user".into());
    by_user.records[0].memory.scope.user = Some("dr-user".into());
    let mut by_agent = queued(&t, "dr:queue", "dr-app", words("dr-queued", 4));
    by_agent.records[0].memory.scope.agent = Some("dr-agent".into());
    let mut by_tenant = queued(&t, "dr:queue", "dr-app", words("dr-queued", 5));
    by_tenant.tenant = "dr-tenant".into();
    by_tenant.records[0].memory.tenant = "dr-tenant".into();
    let stays = queued(&t, "dr:queue", "dr-app", words("dr-queued", 6));
    let writes = [&by_id, &by_source, &by_subject, &by_user, &by_agent, &by_tenant, &stays];
    let queue_of = writes.map(|p| (p.tenant.clone(), p.records[0].memory.id));
    let by_id_record = queue_of[0].1;
    for p in writes {
        e.intake.enqueue(p).await?;
    }

    // And a queued promotion of a record that a hold will keep.
    let promoter = "dr-promoter";
    let mut kept = record(&t, "dr:promoter", MemoryKind::Episodic, words("dr", 50), 0, |m| m.source = "dr-matter-50".into());
    kept.memory.tenant = promoter.into();
    let mut promotion = queued(&t, "dr:promoter", "dr-app", words("dr-queued", 7));
    promotion.tenant = promoter.into();
    promotion.records[0].memory.tenant = promoter.into();
    promotion.records[0].memory.metadata = from(kept.memory.id);
    let (kept_id, promotion_id) = (kept.memory.id, promotion.records[0].memory.id);
    // (An import can bring a record that names the queued one as its source.)
    let mut above = record(&t, "dr:promoter", MemoryKind::Semantic, words("dr", 51), 0, |m| {
        m.source = "dr-matter-50".into();
        m.metadata = from(promotion_id);
    });
    above.memory.tenant = promoter.into();
    let above_id = above.memory.id;
    e.store.insert(&[kept, above]).await?;
    e.intake.enqueue(&promotion).await?;

    // A record that retention took before the backup, and left what was promoted from it: one
    // stored, with a fact derived from that one, and one still queued.
    let left = "dr-left";
    let mut old = record(&t, "dr:left", MemoryKind::Episodic, words("dr", 62), 40, |_| {});
    old.memory.tenant = left.into();
    let went = old.memory.id;
    let of_left = |n: usize, metadata: serde_json::Value| {
        let mut m = record(&t, "dr:left", MemoryKind::Semantic, words("dr", n), 0, |m| m.metadata = metadata);
        m.memory.tenant = left.into();
        m
    };
    let below = of_left(60, from(went));
    let fact = of_left(61, json!({ "source_ids": [below.memory.id.to_string()] }));
    let mut waiting = queued(&t, "dr:left", "dr-app", words("dr-queued", 8));
    waiting.tenant = left.into();
    waiting.records[0].memory.tenant = left.into();
    waiting.records[0].memory.metadata = from(went);
    let (below_id, fact_id, waiting_id) = (below.memory.id, fact.memory.id, waiting.records[0].memory.id);
    e.store.insert(&[old, below, fact]).await?;
    e.intake.enqueue(&waiting).await?;
    e.store.purge_older_than(left, MemoryKind::Episodic, 30).await?;
    if e.store.get(left, went).await?.is_some() || e.intake.pending(left, waiting_id).await?.is_none() {
        problems.push("retention did not take the old record alone, without the queued promotion of it".into());
    }

    // The backup knows none of the holds, the requests or the deletions that follow.
    *backup = Some(live.copy("bk").await?);
    let backup = backup.as_ref().expect("made");

    // One deletion waits for its hold, and for another that is placed later.
    let first = e.hold_place(T, "source", "dr-matter-0", "matter 2026-51", "counsel").await?;
    let waits = e.forget_by(ForgetRequest { source: Some("dr-import-0".into()), actor: Some("dpo".into()), ..Default::default() }).await?;
    let second = e.hold_place(T, "subject", "dr:open", "matter 2026-52", "counsel").await?;
    // The other is finished: its last record is reached only through what went before it.
    let short = e.hold_place(T, "source", "dr-matter-10", "matter 2026-53", "counsel").await?;
    let finished = e.forget_by(ForgetRequest { id: Some(closed_top), actor: Some("dpo".into()), ..Default::default() }).await?;
    e.hold_release(T, short.id, "counsel").await?;
    let (Some(waits_id), Some(finished_id)) = (waits.deletion_id, finished.deletion_id) else { anyhow::bail!("a forget answered without a deletion id") };
    if (waits.deleted, waits.held, finished.deleted, finished.held) != (1, 1, 1, 1) || !ids_of(&e, "dr:closed").await?.is_empty() {
        problems.push(format!("on the live database: ({}, {}) and ({}, {}) deleted and held ((1, 1) twice expected)", waits.deleted, waits.held, finished.deleted, finished.held));
    }
    // A hold that did not delay a deletion but was there meanwhile is released after its end.
    let delays = e.hold_place(late, "source", "dr-matter-20", "matter 2026-54", "counsel").await?;
    let outlives = e.hold_place(late, "subject", "dr:elsewhere", "matter 2026-55", "counsel").await?;
    let ended = e.forget_by(ForgetRequest { tenant: Some(late.into()), id: Some(of_late[0].memory.id), actor: Some("dpo".into()), ..Default::default() }).await?;
    e.hold_release(late, delays.id, "counsel").await?;
    let Some(ended_id) = ended.deletion_id else { anyhow::bail!("a forget answered without a deletion id") };
    if (ended.held, e.deletion(late, ended_id).await?.status) != (1, DeletionStatus::Completed) {
        problems.push("a deletion delayed by one of two holds did not end with that hold".into());
    }
    e.hold_release(late, outlives.id, "counsel").await?;
    // Two deletions whose process dies early: one right after the first erasure, which left a held
    // record; one before it, and another erasure then takes what it matches and leaves the held one.
    let started = |tenant: &str, scope: ForgetScope, value: String| DeletionRequest {
        id: Uuid::new_v4(),
        tenant: tenant.into(),
        scope,
        value,
        actor: "dpo".into(),
        requested_at: Utc::now() - chrono::Duration::minutes(30),
        status: DeletionStatus::Running,
        completed_at: None,
        deleted: 0,
        held: 0,
        executions: 0,
        canaries: vec![],
        certificate: None,
    };
    let mut interrupted = vec![];
    for (tenant, n, records) in [(cut, 30, &of_cut), (handed, 40, &of_handed)] {
        let hold = e.hold_place(tenant, "source", &format!("dr-matter-{n}"), "matter 2026-56", "counsel").await?;
        let d = started(tenant, ForgetScope::Source, format!("dr-import-{n}"));
        e.store.deletion_put(&d).await?;
        let top = records[0].memory.id;
        if tenant == cut {
            let step = DeletionStep { request: d.id, scope: d.scope, value: &d.value };
            e.store.erase_for(tenant, Erase::Record(top), "dpo", &step).await?;
        } else {
            e.store.delete(tenant, top, "another").await?;
        }
        interrupted.push((tenant, d.id, hold.id, records[2].memory.id));
    }
    // A forget by id of a record under a hold takes the queued promotion of it, and leaves the record.
    e.hold_place(promoter, "source", "dr-matter-50", "matter 2026-57", "counsel").await?;
    e.forget_by(ForgetRequest { tenant: Some(promoter.into()), id: Some(kept_id), actor: Some("dpo".into()), ..Default::default() }).await?;
    if e.intake.pending(promoter, promotion_id).await?.is_some() {
        problems.push("the queued promotion of a forgotten record under a hold is still queued".into());
    }
    // A deletion of the record that is gone takes both promotions, and not the fact.
    e.store.delete(left, went, "dpo").await?;
    let live_left = (e.store.get(left, below_id).await?.is_some(), e.intake.pending(left, waiting_id).await?.is_some(), e.store.get(left, fact_id).await?.is_some());
    // All queued writes but one are forgotten before they are stored: one by its id, where the
    // process dies right after, and one by each other scope.
    let died = started(T, ForgetScope::Record, by_id_record.to_string());
    e.store.deletion_put(&died).await?;
    let step = DeletionStep { request: died.id, scope: died.scope, value: &died.value };
    e.store.erase_for(T, Erase::Record(by_id_record), "dpo", &step).await?;
    e.resume_deletions(T).await?;
    let certified = e.deletion(T, died.id).await?.certificate.map(|c| (c.verified, c.records_deleted));
    if certified != Some((true, 1)) {
        problems.push(format!("a queued record forgotten by id, the process stopped after it: certificate {certified:?} ((true, 1) expected)"));
    }
    let by = || ForgetRequest { actor: Some("dpo".into()), ..Default::default() };
    for forget in [
        ForgetRequest { source: Some("dr-queue-import".into()), ..by() },
        ForgetRequest { subject: Some("dr:queue-subject".into()), ..by() },
        ForgetRequest { user: Some("dr-user".into()), ..by() },
        ForgetRequest { agent: Some("dr-agent".into()), ..by() },
        ForgetRequest { tenant: Some("dr-tenant".into()), all: true, confirm: Some("dr-tenant".into()), ..by() },
    ] {
        e.forget_by(forget).await?;
    }
    let ledger = e.store.ledger_export().await?;

    let r = engine_on(base, &backup.url, PgOptions::default(), |_| {}).await?;
    r.store.ledger_apply(&ledger, "cli", T, json!({ "ledger_given": true })).await?;
    let again = r.store.ledger_apply(&ledger, "cli", T, json!({ "ledger_given": true })).await?;
    // One record noted under two requests at one time: two rows, not one row given twice.
    let twin = |request: Uuid| LedgerEntry {
        at: ledger[0].at,
        tenant: T.into(),
        subject: Some("dr:open".into()),
        memory_id: Some(open_low),
        scope: LEDGER_KEPT.into(),
        actor: "deletion".into(),
        detail: Some(json!({ "request": request, "root": open_low })),
    };
    let twins = [twin(Uuid::new_v4()), twin(Uuid::new_v4())];
    let (first_time, second_time) = (r.store.ledger_apply(&twins, "cli", T, json!({})).await?.applied, r.store.ledger_apply(&twins, "cli", T, json!({})).await?.applied);
    if (first_time, second_time) != (2, 0) {
        problems.push(format!("one record noted under two requests at one time: {first_time} rows applied, then {second_time} (2, then 0)"));
    }
    let promoted = (r.intake.pending(promoter, promotion_id).await?.is_some(), r.store.get(promoter, kept_id).await?.is_some(), r.store.get(promoter, above_id).await?.is_some());
    if promoted != (false, true, true) {
        problems.push(format!(
            "after the restore, the queued promotion of a forgotten record under a hold, the record, and a held record promoted from the queued one are there: {promoted:?} ((false, true, true) expected)"
        ));
    }
    let same_left = (r.store.get(left, below_id).await?.is_some(), r.intake.pending(left, waiting_id).await?.is_some(), r.store.get(left, fact_id).await?.is_some());
    if (live_left, same_left) != ((false, false, true), (false, false, true)) {
        problems.push(format!(
            "a deletion of a record that had gone: its stored promotion, its queued one and a fact of the stored one are there {live_left:?}, after the restore {same_left:?} ((false, false, true) twice expected)"
        ));
    }
    // The queue: what was forgotten is gone from it, the last write is still there.
    let mut in_queue = vec![];
    for (tenant, id) in &queue_of {
        in_queue.push(r.intake.pending(tenant, *id).await?.is_some());
    }
    if in_queue != [false, false, false, false, false, false, true] {
        problems.push(format!("after the restore, in the queue (forgotten by id, source, subject, user, agent and tenant, untouched): {in_queue:?}, expected only the last"));
    }
    // A retention pass changes nothing: both holds are there, also the one placed later.
    r.retention_run(Default::default()).await?;
    let left = (ids_of(&r, "dr:open").await?, ids_of(&r, "dr:closed").await?.len());
    let state = r.deletion(T, waits_id).await?;
    let mut keeps = r.deletion_pending(T, waits_id, 10).await?.iter().flat_map(|p| p.holds.clone()).collect::<Vec<_>>();
    keeps.sort();
    let mut both = vec![first.id, second.id];
    both.sort();
    if left != (HashSet::from([open_low]), 0) || again.applied != 0 || (state.status, state.deleted, state.held) != (DeletionStatus::Held, 1, 1) || keeps != both {
        problems.push(format!(
            "after the restore: {} records of the delayed deletion left (the held one), {} of the finished one (0); the delayed one is {:?} with {} deleted and {} held (held, 1, 1) by {} holds (2); a second replay applied {} rows (0)",
            left.0.len(),
            left.1,
            state.status,
            state.deleted,
            state.held,
            keeps.len(),
            again.applied
        ));
    }
    // The finished one is known with its certificate, which the restored chain carries.
    let done = r.deletion(T, finished_id).await?;
    let checked = match &done.certificate {
        Some(c) => Some((c.records_deleted, r.certificate_check(T, c).await?)),
        None => None,
    };
    if checked != Some((1, (true, true))) || r.store.legal_hold_get(T, short.id).await?.is_none_or(|h| h.active()) {
        problems.push(format!(
            "after the restore the finished deletion is {:?} with (records, (hash, in the chain)) {checked:?}, expected (1, (true, true)), and its hold released",
            done.status
        ));
    }
    let active = r.store.legal_holds(late, true).await?.len();
    if active != 0 || r.store.legal_hold_get(late, outlives.id).await?.is_none() {
        problems.push(format!("after the restore {active} holds are active again that were released, one of them after the deletion had ended (0 expected, and that one known)"));
    }
    // The interrupted ones wait there for their holds too, and then count every record they took.
    for (tenant, id, hold, low) in interrupted {
        r.resume_deletions(tenant).await?;
        let waits: Vec<Uuid> = r.deletion_pending(tenant, id, 10).await?.iter().map(|p| p.memory_id).collect();
        let status = r.deletion(tenant, id).await?.status;
        r.hold_release(tenant, hold, "counsel").await?;
        let done = r.deletion(tenant, id).await?.certificate.map(|c| (c.verified, c.records_deleted));
        // (Of a deletion by source: the record that matched, if it took that one, and the noted one.)
        let counted = if tenant == cut { 2 } else { 1 };
        if waits != [low] || status != DeletionStatus::Held || done != Some((true, counted)) || !r.list(Some(tenant.into()), None, None, 10, 0, true).await?.is_empty() {
            problems.push(format!("{tenant}: an interrupted deletion is {status:?} after the restore with {} records noted (held, 1), certificate {done:?} after the release ((true, {counted}) expected)", waits.len()));
        }
    }
    // The holds are released in the restored database: the deletion is carried out there.
    r.hold_release(T, first.id, "counsel").await?;
    let still = ids_of(&r, "dr:open").await?.len();
    r.hold_release(T, second.id, "counsel").await?;
    let done = r.deletion(T, waits_id).await?;
    let gone = ids_of(&r, "dr:open").await?.is_empty();
    let certified = done.certificate.as_ref().map(|c| (c.verified, c.records_deleted));
    if still != 1 || !gone || certified != Some((true, 2)) {
        problems.push(format!(
            "the holds released in the restored database: {still} left after the first (1), all gone after the second: {gone}, certificate {certified:?} ((true, 2) expected)"
        ));
    }
    let (n, broken) = r.store.audit_verify().await?;
    if broken.is_some() {
        problems.push(format!("the restored audit chain is broken at {broken:?} of {n}"));
    }
    verdict(
        problems,
        format!(
            "{} ledger rows re-applied: 6 of 7 queued writes gone, 1 delayed deletion held by 2 holds and finished after their release, 1 finished deletion with its certificate",
            ledger.len()
        ),
        "no queued record that was forgotten comes back; a deletion a hold delays waits in the restored database for the same holds, and is then carried out and certified",
    )
}

/// Whether `running` comes to wait for a lock of another transaction, in a statement that names
/// `statement`; false if it ends first, or does not come to it within ten seconds. That it takes long
/// says nothing: it may not have come to the lock yet.
async fn waits_for_a_lock<F: std::future::Future + Unpin>(watch: &mut sqlx::PgConnection, statement: &str, running: &mut F) -> anyhow::Result<bool> {
    for _ in 0..200 {
        if tokio::time::timeout(std::time::Duration::from_millis(50), &mut *running).await.is_ok() {
            return Ok(false);
        }
        let at_a_lock = "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE '%' || $1 || '%')";
        if sqlx::query_scalar(at_a_lock).bind(statement).fetch_one(&mut *watch).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A replay takes the row of a request it brings before the tenant's guard, as an erasure for that request
/// does, and each guard once: also for two tenants that have the same one.
pub(crate) async fn a_replay_takes_locks_in_one_order(e: &Engine, url: &str, problems: &mut Vec<String>) -> anyhow::Result<()> {
    use sqlx::Connection;
    let (mut other, mut watch) = (sqlx::PgConnection::connect(url).await?, sqlx::PgConnection::connect(url).await?);
    let twins = "SELECT min(t), max(t) FROM (SELECT 'twin-' || i AS t FROM generate_series(1, 400000) AS i) AS n GROUP BY hashtext(t) HAVING count(*) > 1 ORDER BY 1 LIMIT 1";
    let (one, two): (String, String) = sqlx::query_as(twins).fetch_one(&mut watch).await?;
    let request = DeletionRequest {
        id: Uuid::new_v4(),
        tenant: two.clone(),
        scope: ForgetScope::Source,
        value: "twins".into(),
        actor: "dpo".into(),
        requested_at: Utc::now(),
        status: DeletionStatus::Running,
        completed_at: None,
        deleted: 0,
        held: 0,
        executions: 0,
        canaries: vec![],
        certificate: None,
    };
    e.store.deletion_put(&request).await?;
    let row = |tenant: &str, id: Uuid, scope: &str, detail: Option<serde_json::Value>| LedgerEntry {
        at: Utc::now(),
        tenant: tenant.into(),
        subject: None,
        memory_id: Some(id),
        scope: scope.into(),
        actor: "dpo".into(),
        detail,
    };
    for held_is_the_row in [true, false] {
        let of_request = Some(serde_json::to_value(RequestRow { request: request.clone(), holds: vec![] })?);
        let ledger = [row(&one, Uuid::new_v4(), "memory", None), row(&two, request.id, LEDGER_REQUEST, of_request)];
        let mut tx = other.begin().await?;
        let (what, waits_at) = if held_is_the_row {
            sqlx::query("SELECT 1 FROM mh_deletion_request WHERE id = $1 FOR NO KEY UPDATE").bind(request.id).execute(&mut *tx).await?;
            ("the request's row", "mh_deletion_request")
        } else {
            sqlx::query("SELECT pg_advisory_xact_lock_shared(7270005, hashtext($1))").bind(&two).execute(&mut *tx).await?;
            ("a guard two tenants have", "pg_advisory_xact_lock")
        };
        let replay = e.store.ledger_apply(&ledger, "cli", T, json!({}));
        tokio::pin!(replay);
        let waited = waits_for_a_lock(&mut watch, waits_at, &mut replay).await?;
        // What it has of the guard while it waits: nothing, or whoever it waits for could not go on.
        let has =
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND classid::int8 = 7270005 AND objid::int8 = hashtext($1)::int8 & 4294967295 AND granted AND pid <> $2";
        let mine: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *tx).await?;
        let guards: i64 = sqlx::query_scalar(has).bind(&two).bind(mine).fetch_one(&mut watch).await?;
        tx.commit().await?;
        let applied = if waited { replay.await?.applied } else { 0 };
        if !waited || guards != 0 || applied != 2 {
            problems.push(format!(
                "a replay that needs {what}, which another transaction has: it waited {waited}, with {guards} guards in its hands (0), and applied {applied} rows (2)"
            ));
        }
    }
    Ok(())
}

/// Postgres runs an erasure for a request and its completion on two connections. Whichever comes
/// first, the other waits for it: no completion misses a record being noted, and nothing is erased
/// or noted for a request being completed. (Lite has one writer at a time.)
pub(crate) async fn completion_and_erasure_take_turns(e: &Engine, url: &str, t: &Memory, problems: &mut Vec<String>) -> anyhow::Result<()> {
    use sqlx::Connection;
    let (mut other, mut watch) = (sqlx::PgConnection::connect(url).await?, sqlx::PgConnection::connect(url).await?);
    for completion_first in [true, false] {
        let source = format!("turns-{completion_first}");
        let root = record(t, "turns", MemoryKind::Semantic, words(&source, 0), 0, |m| m.source = source.clone());
        let below = record(t, "turns", MemoryKind::Semantic, words(&source, 1), 0, |m| {
            (m.source, m.metadata) = (format!("{source}-matter"), json!({ "promoted_from": [root.memory.id.to_string()] }));
        });
        let (root_id, below_id) = (root.memory.id, below.memory.id);
        e.store.insert(&[root, below]).await?;
        let hold = e.hold_place(T, "source", &format!("{source}-matter"), "matter 2026-45", "counsel").await?;
        let d = DeletionRequest {
            id: Uuid::new_v4(),
            tenant: T.into(),
            scope: ForgetScope::Source,
            value: source.clone(),
            actor: "dpo".into(),
            requested_at: Utc::now(),
            status: DeletionStatus::Running,
            completed_at: None,
            deleted: 0,
            held: 0,
            executions: 0,
            canaries: vec![],
            certificate: None,
        };
        e.store.deletion_put(&d).await?;
        let step = DeletionStep { request: d.id, scope: d.scope, value: &d.value };
        let done = DeletionRequest { status: DeletionStatus::Completed, completed_at: Some(Utc::now()), ..d.clone() };
        // The first of the two, under way on a connection of its own.
        let mut tx = other.begin().await?;
        if completion_first {
            sqlx::query("UPDATE mh_deletion_request SET status = 'completed' WHERE id = $1").bind(d.id).execute(&mut *tx).await?;
        } else {
            sqlx::query("SELECT 1 FROM mh_deletion_request WHERE id = $1 FOR NO KEY UPDATE").bind(d.id).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO mh_deletion_pending (tenant, request_id, memory_id, root_id, noted_at) VALUES ($1, $2, $3, $4, now())")
                .bind(T)
                .bind(d.id)
                .bind(below_id)
                .bind(root_id)
                .execute(&mut *tx)
                .await?;
        }
        let second = async {
            if completion_first {
                e.store.erase_for(T, Erase::Record(root_id), "dpo", &step).await.map(|_| ())
            } else {
                e.store.deletion_put(&done).await
            }
        };
        tokio::pin!(second);
        let waited = waits_for_a_lock(&mut watch, "mh_deletion_request", &mut second).await?;
        // An erasure for the request takes the guard after its row: whoever waits for the row must not have it,
        // shared (an erasure) or exclusive (a completion). Only an exclusive probe sees both.
        let guard_free: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(7270005, hashtext($1))").bind(T).fetch_one(&mut *tx).await?;
        if !guard_free {
            problems.push(format!("the other waits for the request's row with the tenant's guard in its hands (a completion first: {completion_first}): an erasure for the request would wait for it in turn"));
        }
        tx.commit().await?;
        let answered = if waited { second.await.is_ok() } else { false };
        let (root_there, noted) = (e.store.get(T, root_id).await?.is_some(), e.deletion_pending(T, d.id, 10).await?.len());
        let status = e.deletion(T, d.id).await?.status;
        let right = if completion_first { !answered && noted == 0 && status == DeletionStatus::Completed } else { answered && noted == 1 && status == DeletionStatus::Running };
        if !waited || !root_there || !right {
            problems.push(format!(
                "{} first: the other waited {waited}, answered without an error {answered}; the root is there {root_there}, {noted} records noted, the request is {status:?}",
                if completion_first { "a completion" } else { "an erasure" }
            ));
        }
        e.hold_release(T, hold.id, "counsel").await?;
    }
    // Another erasure takes a match that was written after the request looked for the last time, and hands
    // the request what a hold keeps below it. The completion waits for its end, and then finds the note.
    let late = record(t, "turns-late", MemoryKind::Episodic, words("turns-late", 0), 0, |m| m.source = "turns-late".into());
    let below = record(t, "turns-late", MemoryKind::Semantic, words("turns-late", 1), 0, |m| {
        (m.source, m.metadata) = ("turns-late-matter".into(), json!({ "promoted_from": [late.memory.id.to_string()] }));
    });
    let late_id = late.memory.id;
    e.store.insert(&[late, below]).await?;
    let hold = e.hold_place(T, "source", "turns-late-matter", "matter 2026-63", "counsel").await?;
    let d = DeletionRequest {
        id: Uuid::new_v4(),
        tenant: T.into(),
        scope: ForgetScope::Source,
        value: "turns-late".into(),
        actor: "dpo".into(),
        requested_at: Utc::now(),
        status: DeletionStatus::Running,
        completed_at: None,
        deleted: 0,
        held: 0,
        executions: 0,
        canaries: vec![],
        certificate: None,
    };
    e.store.deletion_put(&d).await?;
    let done = DeletionRequest { status: DeletionStatus::Completed, completed_at: Some(Utc::now()), ..d.clone() };
    let mut tx = other.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared(7270005, hashtext($1))").bind(T).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM mh_memory WHERE id = $1").bind(late_id).execute(&mut *tx).await?;
    let waited = {
        let completion = e.store.deletion_put(&done);
        tokio::pin!(completion);
        let waited = waits_for_a_lock(&mut watch, "pg_advisory_xact_lock", &mut completion).await?;
        tx.commit().await?;
        if waited {
            completion.await?;
        }
        waited
    };
    let (status, noted) = (e.deletion(T, d.id).await?.status, e.deletion_pending(T, d.id, 10).await?.len());
    if !waited || status != DeletionStatus::Running || noted != 1 {
        problems.push(format!("a completion while another erasure hands the request a record: it waited {waited}, the request is {status:?} (running) with {noted} noted (1)"));
    }
    e.hold_release(T, hold.id, "counsel").await?;
    // The record a request found by its source goes while its erasure waits for the lock on it, and another
    // that matches is there under its id. The erasure has no lock on that one, which could be replaced in
    // turn before it is deleted: it is left to the next pass.
    let [first, next] = [0, 1].map(|n| record(t, "turns", MemoryKind::Semantic, words("turns-gone", n), 0, |m| m.source = "turns-gone".into()));
    let (id, next_id) = (first.memory.id, next.memory.id);
    e.store.insert(&[first, next]).await?;
    let (request, value) = (Uuid::new_v4(), "turns-gone".to_string());
    let step = DeletionStep { request, scope: ForgetScope::Source, value: &value };
    let mut tx = other.begin().await?;
    for (from, to) in [(id, Uuid::new_v4()), (next_id, id)] {
        sqlx::query("UPDATE mh_memory SET id = $2 WHERE id = $1").bind(from).bind(to).execute(&mut *tx).await?;
    }
    let mut erase = e.store.erase_for(T, Erase::Record(id), "dpo", &step);
    let waited = waits_for_a_lock(&mut watch, "FROM mh_memory", &mut erase).await?;
    tx.commit().await?;
    let deleted = if waited { erase.await?.map(|d| d.deleted) } else { None };
    if deleted != Some(0) || e.store.get(T, id).await?.is_none() {
        problems.push(format!("a record that took the place of one whose erasure waited for its lock ({waited}): {deleted:?} erased without a lock on it (0)"));
    }
    // An erasure is under way that can't know of a request that comes meanwhile. The request waits for
    // its end: what it took is then no match of the request, and not in its sample either.
    let root = record(t, "turns-new", MemoryKind::Episodic, words("turns-new", 0), 0, |m| m.source = "turns-new".into());
    let below = record(t, "turns-new-other", MemoryKind::Semantic, words("turns-new", 1), 0, |m| {
        (m.source, m.metadata) = ("turns-new-matter".into(), json!({ "promoted_from": [root.memory.id.to_string()] }));
    });
    let (root_id, below_id) = (root.memory.id, below.memory.id);
    e.store.insert(&[root, below]).await?;
    let hold = e.hold_place(T, "source", "turns-new-matter", "matter 2026-60", "counsel").await?;
    let mut tx = other.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared(7270005, hashtext($1))").bind(T).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM mh_memory WHERE id = $1").bind(root_id).execute(&mut *tx).await?;
    let forget = e.forget_by(ForgetRequest { tenant: Some(T.into()), source: Some("turns-new".into()), actor: Some("dpo".into()), ..Default::default() });
    tokio::pin!(forget);
    let waited = waits_for_a_lock(&mut watch, "pg_advisory_xact_lock", &mut forget).await?;
    let unknown: bool = sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM mh_deletion_request WHERE value = 'turns-new')").fetch_one(&mut watch).await?;
    tx.commit().await?;
    let d = if waited {
        let done = forget.await?;
        Some(e.deletion(T, done.deletion_id.unwrap_or_default()).await?)
    } else {
        // (It waits elsewhere, for the record, with locks of its own.)
        let _ = forget.await;
        None
    };
    if !waited
        || !unknown
        || d.as_ref().is_none_or(|d| d.status != DeletionStatus::Completed || !d.canaries.is_empty() || d.deleted != 0)
        || e.store.get(T, below_id).await?.is_none()
    {
        problems.push(format!(
            "a forget that came during an erasure of its only match: it waited {waited}, stored only after that {unknown}, {:?} (completed, with nothing in its sample and nothing deleted)",
            d.map(|d| (d.status, d.canaries.len(), d.deleted))
        ));
    }
    e.hold_release(T, hold.id, "counsel").await?;
    other.close().await?;
    watch.close().await?;
    Ok(())
}

/// A record promoted from a noted one is being written when an erasure takes the noted one, by the
/// subject or for the request itself: the erasure waits, so that the request is not completed between the
/// two, before the notes of the new record can be seen.
pub(crate) async fn a_new_descendant_and_an_erasure_take_turns(e: &Engine, url: &str, t: &Memory, problems: &mut Vec<String>) -> anyhow::Result<()> {
    use sqlx::Connection;
    let (mut writing, mut watch) = (sqlx::PgConnection::connect(url).await?, sqlx::PgConnection::connect(url).await?);
    let mut look = sqlx::PgConnection::connect(url).await?;
    for by_subject in [true, false] {
        let name = format!("writes-{by_subject}");
        let entry = memhouse_core::intake::AuditEntry { actor: "counsel".into(), action: "hold.release".into(), subject: None, memory_id: None, detail: json!({}) };
        let first = record(t, &name, MemoryKind::Episodic, words(&name, 0), 0, |m| m.source = format!("{name}:gone"));
        let from = |id: Uuid| json!({ "promoted_from": [id.to_string()] });
        let noted = record(t, &name, MemoryKind::Semantic, words(&name, 1), 0, |m| (m.source, m.metadata) = (format!("{name}:one"), from(first.memory.id)));
        let new = record(t, &format!("{name}-other"), MemoryKind::Semantic, words(&name, 2), 0, |m| m.source = format!("{name}:two"));
        let (noted_id, new_id) = (noted.memory.id, new.memory.id);
        e.store.insert(&[first, noted, new]).await?;
        let one = e.hold_place(T, "source", &format!("{name}:one"), "matter 2026-48", "counsel").await?;
        let two = e.hold_place(T, "source", &format!("{name}:two"), "matter 2026-49", "counsel").await?;
        let asked = ForgetRequest { tenant: Some(T.into()), source: Some(format!("{name}:gone")), actor: Some("dpo".into()), ..Default::default() };
        let Some(request) = e.forget_by(asked).await?.deletion_id else { anyhow::bail!("a forget by source answered without a deletion id") };
        e.store.legal_hold_release(T, one.id, "counsel", &entry).await?;
        let mut tx = writing.begin().await?;
        sqlx::query("UPDATE mh_memory SET metadata = $2 WHERE id = $1").bind(new_id).bind(from(noted_id)).execute(&mut *tx).await?;
        let erase = async {
            if by_subject {
                e.store.delete_subject(T, &name, "bench", true).await.map(|_| ())
            } else {
                e.resume_deletions_all(T).await.map(|_| ())
            }
        };
        tokio::pin!(erase);
        let (mut ended, mut blocked) = (false, false);
        for _ in 0..200 {
            if tokio::time::timeout(std::time::Duration::from_millis(50), &mut erase).await.is_ok() {
                ended = true;
                break;
            }
            let at_a_lock = "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE '%mh_memory%')";
            blocked = sqlx::query_scalar(at_a_lock).fetch_one(&mut watch).await?;
            if blocked {
                break;
            }
        }
        let early = sqlx::query("UPDATE mh_deletion_request SET status = 'completed' WHERE id = $1").bind(request);
        let early = if ended { early.execute(&mut watch).await?.rows_affected() } else { 0 };
        tx.commit().await?;
        if !ended {
            erase.await?;
        }
        let there = (e.store.get(T, noted_id).await?.is_some(), e.store.get(T, new_id).await?.is_some());
        let pending: Vec<Uuid> = e.deletion_pending(T, request, 10).await?.iter().map(|p| p.memory_id).collect();
        let status = e.deletion(T, request).await?.status;
        if !blocked || early != 0 || there != (false, true) || pending != [new_id] || status == DeletionStatus::Completed {
            problems.push(format!(
                "a record written from a noted one while that is erased (by subject: {by_subject}): the erasure waited {blocked}, completed early {early} times (0), the two are there {there:?} ((false, true)), {} noted (the new one), the request is {status:?}",
                pending.len()
            ));
        }
        e.hold_release(T, two.id, "counsel").await?;
        if e.deletion(T, request).await?.status != DeletionStatus::Completed || e.store.get(T, new_id).await?.is_some() {
            problems.push(format!("the request (by subject: {by_subject}) did not reach the new record once its hold was released"));
        }
    }
    // The same with the first note of the source: whichever comes first, the new record is noted.
    for writer_first in [true, false] {
        let name = format!("notes-{writer_first}");
        let first = record(t, &name, MemoryKind::Episodic, words(&name, 0), 0, |m| m.source = format!("{name}:gone"));
        let from = |id: Uuid| json!({ "promoted_from": [id.to_string()] });
        let kept = record(t, &name, MemoryKind::Semantic, words(&name, 1), 0, |m| (m.source, m.metadata) = (format!("{name}:held"), from(first.memory.id)));
        let new = record(t, &format!("{name}-other"), MemoryKind::Semantic, words(&name, 2), 0, |m| m.source = format!("{name}:held"));
        let (first_id, kept_id, new_id) = (first.memory.id, kept.memory.id, new.memory.id);
        e.store.insert(&[first, kept, new]).await?;
        let hold = e.hold_place(T, "source", &format!("{name}:held"), "matter 2026-50", "counsel").await?;
        let link = || sqlx::query("UPDATE mh_memory SET metadata = $2 WHERE id = $1").bind(new_id).bind(from(kept_id));
        let blocked = "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE '%mh_memory%')";
        let (mut waited, mut noted) = (false, vec![]);
        if writer_first {
            let mut tx = writing.begin().await?;
            link().execute(&mut *tx).await?;
            let forget = e.forget_by(ForgetRequest { tenant: Some(T.into()), source: Some(format!("{name}:gone")), actor: Some("dpo".into()), ..Default::default() });
            tokio::pin!(forget);
            for _ in 0..200 {
                if tokio::time::timeout(std::time::Duration::from_millis(50), &mut forget).await.is_ok() {
                    break;
                }
                waited = sqlx::query_scalar(blocked).fetch_one(&mut watch).await?;
                if waited {
                    break;
                }
            }
            tx.commit().await?;
            if waited {
                if let Some(request) = forget.await?.deletion_id {
                    noted = e.deletion_pending(T, request, 10).await?.iter().map(|p| p.memory_id).collect();
                }
            }
        } else {
            // What the erasure does, held open before it commits.
            let request = Uuid::new_v4();
            let mut tx = watch.begin().await?;
            sqlx::query("SELECT 1 FROM mh_memory WHERE id = $1 FOR UPDATE").bind(kept_id).execute(&mut *tx).await?;
            let write = link().execute(&mut writing);
            tokio::pin!(write);
            waited = waits_for_a_lock(&mut look, "UPDATE mh_memory", &mut write).await?;
            sqlx::query("INSERT INTO mh_deletion_pending (tenant, request_id, memory_id, root_id, noted_at) VALUES ($1, $2, $3, $4, now())")
                .bind(T)
                .bind(request)
                .bind(kept_id)
                .bind(first_id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            if waited {
                write.await?;
            }
            noted.extend(sqlx::query_scalar::<_, Uuid>("SELECT memory_id FROM mh_deletion_pending WHERE request_id = $1").bind(request).fetch_all(&mut watch).await?);
        }
        if !waited || noted.iter().copied().collect::<HashSet<_>>() != HashSet::from([kept_id, new_id]) {
            problems.push(format!(
                "a record written while its source is noted for the first time (the writer first: {writer_first}): the other waited {waited}, {} noted (2)",
                noted.len()
            ));
        }
        e.hold_release(T, hold.id, "counsel").await?;
    }
    // An erasure locks a source, and then what is below it. A change that leaves the links as they are does not
    // wait for the source, and one that adds a link waits before it locks the record: neither can wait
    // for an erasure that waits for it.
    // (An imported promotion can name records in both links, also of another subject, whose erasure the
    // subject's lock does not hold back.)
    for link in ["promoted_from", "source_ids"] {
        let subject = format!("order-{link}");
        let [old, more] = [0, 1].map(|n| record(t, &subject, MemoryKind::Semantic, words(&subject, n), 0, |_| {}));
        let evidence = record(t, &format!("{subject}-other"), MemoryKind::Episodic, words(&subject, 2), 0, |_| {});
        let (old_id, more_id, evidence_id) = (old.memory.id, more.memory.id, evidence.memory.id);
        let below = record(t, &subject, MemoryKind::Semantic, words(&subject, 3), 0, |m| {
            m.metadata = json!({ "promoted_from": [old_id.to_string()], "promoted_from_kinds": ["semantic"], "source_ids": [evidence_id.to_string()] });
        });
        let below_id = below.memory.id;
        e.store.insert(&[old, more, evidence, below]).await?;
        let mut tx = watch.begin().await?;
        let taken = if link == "source_ids" { evidence_id } else { old_id };
        sqlx::query("SELECT 1 FROM mh_memory WHERE id = $1 FOR UPDATE").bind(taken).execute(&mut *tx).await?;
        let confirm = sqlx::query("UPDATE mh_memory SET metadata = metadata || '{\"confirmed_by\": \"bench\"}' WHERE id = $1").bind(below_id).execute(&mut writing);
        let confirmed = tokio::time::timeout(std::time::Duration::from_secs(10), confirm).await.is_ok_and(|r| r.is_ok_and(|r| r.rows_affected() == 1));
        let entry = memhouse_core::intake::AuditEntry { actor: "bench".into(), action: "memory.promote".into(), subject: None, memory_id: None, detail: json!({}) };
        let (sources, kinds) = ([more_id], ["semantic".to_string()]);
        let mut merge = e.store.promotion_merge(T, below_id, &sources, &kinds, &[], &entry);
        let waited = waits_for_a_lock(&mut look, "mh_memory", &mut merge).await?;
        let free = sqlx::query("SELECT 1 FROM mh_memory WHERE id = $1 FOR UPDATE NOWAIT").bind(below_id).execute(&mut *tx).await.is_ok();
        tx.rollback().await?;
        let merged = waited && merge.await?;
        if !confirmed || !waited || !free || !merged {
            problems.push(format!(
                "while an erasure has a source locked ({link}): a change of the record below that leaves its links was made {confirmed}; one that adds a link waited {waited} without a lock on the record {free}, and was then made {merged}"
            ));
        }
    }
    writing.close().await?;
    watch.close().await?;
    look.close().await?;
    Ok(())
}

/// A hold is not released in the middle of an erasure. A process of an earlier version does not
/// wait for that; then the record goes, and no row stays that would lead to another with its id.
pub(crate) async fn hold_ends_during_an_erasure(e: &Engine, url: &str, t: &Memory, problems: &mut Vec<String>) -> anyhow::Result<()> {
    use sqlx::Connection;
    let mut other = sqlx::PgConnection::connect(url).await?;
    let root_id = Uuid::new_v4();
    let below = record(t, "ends", MemoryKind::Semantic, words("ends", 0), 0, |m| {
        (m.source, m.metadata) = ("ends-matter".into(), json!({ "promoted_from": [root_id.to_string()] }));
    });
    let below_id = below.memory.id;
    e.store.insert(&[below]).await?;
    // Through the service: the release waits for the erasure under way.
    let hold = e.hold_place(T, "source", "ends-matter", "matter 2026-46", "counsel").await?;
    let mut tx = other.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared(7270005, hashtext($1))").bind(T).execute(&mut *tx).await?;
    let release = e.hold_release(T, hold.id, "counsel");
    tokio::pin!(release);
    let mut watch = sqlx::PgConnection::connect(url).await?;
    let waited = waits_for_a_lock(&mut watch, "pg_advisory_xact_lock(7270005", &mut release).await?;
    watch.close().await?;
    tx.commit().await?;
    if waited {
        release.await?;
    } else {
        problems.push("a hold was released while an erasure of its tenant was under way".into());
    }
    // By an earlier version: the hold ends after the erasure has read what it keeps, and before it
    // deletes. (The root is gone already, so the first thing the erasure writes is that delete.)
    let hold = e.hold_place(T, "source", "ends-matter", "matter 2026-47", "counsel").await?;
    let d = DeletionRequest {
        id: Uuid::new_v4(),
        tenant: T.into(),
        scope: ForgetScope::Record,
        value: root_id.to_string(),
        actor: "dpo".into(),
        requested_at: Utc::now(),
        status: DeletionStatus::Running,
        completed_at: None,
        deleted: 0,
        held: 0,
        executions: 0,
        canaries: vec![],
        certificate: None,
    };
    e.store.deletion_put(&d).await?;
    let step = DeletionStep { request: d.id, scope: d.scope, value: &d.value };
    let mut tx = other.begin().await?;
    sqlx::query("LOCK TABLE mh_memory IN SHARE MODE").execute(&mut *tx).await?;
    let erase = e.store.erase_for(T, Erase::Record(root_id), "dpo", &step);
    tokio::pin!(erase);
    // The erasure waits at that delete, not before it reads the holds.
    let mut watch = sqlx::PgConnection::connect(url).await?;
    let mut waited = false;
    for _ in 0..200 {
        if tokio::time::timeout(std::time::Duration::from_millis(50), &mut erase).await.is_ok() {
            break;
        }
        // (By its lock: the view cuts a long statement short.)
        let at_the_delete = "SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING (pid) \
                             WHERE l.relation = 'mh_memory'::regclass AND NOT l.granted AND l.mode = 'RowExclusiveLock' AND a.query LIKE '%RECURSIVE dep%')";
        waited = sqlx::query_scalar(at_the_delete).fetch_one(&mut watch).await?;
        if waited {
            break;
        }
    }
    watch.close().await?;
    sqlx::query("UPDATE mh_legal_hold SET released_at = now(), released_by = 'counsel' WHERE id = $1").bind(hold.id).execute(&mut *tx).await?;
    tx.commit().await?;
    if waited {
        erase.await?;
    }
    let gone = e.store.get(T, below_id).await?.is_none();
    let left: i64 = sqlx::query_scalar("SELECT (SELECT count(*) FROM mh_deletion_kept WHERE memory_id = $1) + (SELECT count(*) FROM mh_deletion_pending WHERE memory_id = $1)")
        .bind(below_id)
        .fetch_one(&mut other)
        .await?;
    if !waited || !gone || left != 0 {
        problems.push(format!("a hold that ended during an erasure: the erasure waited {waited}, the record is gone {gone}, {left} rows still name it (0)"));
    }
    other.close().await?;
    Ok(())
}

/// Before schema 18 Postgres kept what a hold left below an erased record as a list of ids in
/// `mh_meta`. A start takes the lists over, without the ids whose record has gone or that another
/// record has by now, and a forget of the erased record still reaches what was kept. An upgrade
/// that stops half-way leaves the lists with the old version, and a list that a process of an
/// earlier version writes afterwards is taken into the table as it is written.
pub(crate) async fn kept_lists_are_taken_over(e: &Engine, url: &str, t: &Memory, problems: &mut Vec<String>) -> anyhow::Result<()> {
    use sqlx::Connection;
    let mut c = sqlx::PgConnection::connect(url).await?;
    // Two kept records came from the root, one of the list was promoted from the first and one since. Six more may have the
    // id of one that has gone: one names another id of the list, whose record has gone, one names nothing, one a record erased before the root, one a record erased
    // with the root, one another id of the list, but the ledger has its own id as erased once, and one a
    // record erased later, by a forget of the root or by any other. One more is deleted while the lists are taken over.
    let (root, between_id, elsewhere_id, later_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let ledger = "INSERT INTO mh_deletion_ledger (tenant, subject, memory_id, scope, actor) SELECT $1, 'listed', i, 'record', 'bench' FROM unnest($2::uuid[]) AS t(i)";
    for together in [vec![elsewhere_id], vec![root, between_id], vec![later_id]] {
        sqlx::query(ledger).bind(T).bind(together).execute(&mut c).await?;
    }
    let from = |id: Uuid| json!({ "promoted_from": [id.to_string()] });
    let dead_id = Uuid::new_v4();
    let near = record(t, "listed", MemoryKind::Semantic, words("listed", 1), 0, |m| m.metadata = from(root));
    // (A cascade also follows the keys of an object.)
    let keyed = record(t, "listed", MemoryKind::Semantic, words("listed", 9), 0, |m| m.metadata = json!({ "promoted_from": { root.to_string(): true } }));
    let keyed_id = keyed.memory.id;
    let going = record(t, "listed", MemoryKind::Semantic, words("listed", 8), 0, |m| m.metadata = from(root));
    let going_id = going.memory.id;
    let others = [
        record(t, "listed", MemoryKind::Semantic, words("listed", 3), 0, |_| {}),
        record(t, "listed", MemoryKind::Semantic, words("listed", 4), 0, |m| m.metadata = from(elsewhere_id)),
        record(t, "listed", MemoryKind::Semantic, words("listed", 5), 0, |m| m.metadata = from(dead_id)),
        record(t, "listed", MemoryKind::Semantic, words("listed", 2), 0, |m| m.metadata = from(between_id)),
        record(t, "listed", MemoryKind::Semantic, words("listed", 10), 0, |m| m.metadata = from(later_id)),
        record(t, "listed", MemoryKind::Semantic, words("listed", 16), 0, |m| m.metadata = from(dead_id)),
    ];
    let near_id = near.memory.id;
    let chained = record(t, "listed", MemoryKind::Semantic, words("listed", 15), 0, |m| m.metadata = from(near_id));
    let chained_id = chained.memory.id;
    let last = record(t, "listed", MemoryKind::Semantic, words("listed", 7), 0, |m| m.metadata = from(near_id));
    let other_ids: Vec<Uuid> = others.iter().map(|r| r.memory.id).collect();
    sqlx::query(ledger).bind(T).bind([other_ids[2]]).execute(&mut c).await?;
    e.store.insert(&[near, last, keyed, going, chained]).await?;
    // And what an earlier version stored with the id in capitals, in each form of a link: found since the upgrade.
    let capitals = root.to_string().to_uppercase();
    let links = [json!({ "promoted_from": [7, capitals] }), json!({ "promoted_from": { capitals.as_str(): true } }), json!({ "source_ids": format!("{{{capitals}}}") })];
    let capital = |(n, link): (usize, serde_json::Value)| record(t, "listed", MemoryKind::Semantic, words("listed", 11 + n), 0, |m| m.metadata = link);
    e.store.insert(&links.into_iter().enumerate().map(capital).collect::<Vec<_>>()).await?;
    // Two keys that spell one id: one gets the form that is looked for, and no value is lost.
    let (low, braced) = (root.to_string(), root.braced().to_string());
    for (before, after) in [
        (json!({ capitals.as_str(): 1, braced.as_str(): 2, "x": 3, "y": 4 }), json!({ low.as_str(): 1, braced.as_str(): 2, "x": 3, "y": 4 })),
        (json!({ capitals.as_str(): 1, low.as_str(): 2 }), json!({ capitals.as_str(): 1, low.as_str(): 2 })),
    ] {
        let written: serde_json::Value = sqlx::query_scalar("SELECT mh_canonical_links($1)").bind(json!({ "source_ids": before.clone() })).fetch_one(&mut c).await?;
        if written["source_ids"] != after {
            problems.push(format!("the upgrade writes the keys of a link {before} as {}", written["source_ids"]));
        }
    }
    e.store.insert(&others).await?;
    // A ledger row that says a hold kept the record is no erasure of it.
    let kept_row = "INSERT INTO mh_deletion_ledger (tenant, subject, memory_id, scope, actor, detail) VALUES ($1, 'listed', $2, 'kept', 'bench', $3)";
    let kept_detail = json!({ "request": Uuid::new_v4(), "root": Uuid::new_v4() });
    sqlx::query(kept_row).bind(T).bind(near_id).bind(&kept_detail).execute(&mut c).await?;
    // Written before the upgrade: the trigger for later ones was not there.
    let list = "INSERT INTO mh_meta (key, value) VALUES ($1, $2)";
    sqlx::query("ALTER TABLE mh_meta DISABLE TRIGGER mh_deletion_kept_list").execute(&mut c).await?;
    sqlx::query(list)
        .bind(format!("state.deletion.kept.{T}.{root}"))
        .bind(json!([near_id, keyed_id, going_id, other_ids[0], other_ids[1], other_ids[2], other_ids[3], other_ids[4], other_ids[5], chained_id, dead_id]).to_string())
        .execute(&mut c)
        .await?;
    sqlx::query("ALTER TABLE mh_meta ENABLE TRIGGER mh_deletion_kept_list").execute(&mut c).await?;
    // An upgrade that stops where it would write the new version.
    let stop = "CREATE FUNCTION bench_stop() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'stopped'; END $$; \
                UPDATE mh_meta SET value = '17' WHERE key = 'schema_version'; \
                CREATE TRIGGER bench_stop BEFORE UPDATE ON mh_meta FOR EACH ROW WHEN (NEW.key = 'schema_version') EXECUTE FUNCTION bench_stop();";
    sqlx::raw_sql(stop).execute(&mut c).await?;
    let stopped = engine_on(e, url, PgOptions::default(), |_| {}).await.is_err();
    sqlx::raw_sql("DROP TRIGGER bench_stop ON mh_meta; DROP FUNCTION bench_stop();").execute(&mut c).await?;
    let version: String = sqlx::query_scalar("SELECT value FROM mh_meta WHERE key = 'schema_version'").fetch_one(&mut c).await?;
    let lists: i64 = sqlx::query_scalar("SELECT count(*) FROM mh_meta WHERE key LIKE 'state.deletion.kept.%'").fetch_one(&mut c).await?;
    if !stopped || version != "17" || lists != 1 {
        problems.push(format!("an upgrade that stopped ({stopped}) left schema version {version} (17) and {lists} lists of kept ids (1)"));
    }
    // The start stands at the new version, with the lists taken over and nothing committed, when the
    // record is deleted: the delete waits, and then takes the new row with it.
    let mut other = sqlx::PgConnection::connect(url).await?;
    let mut tx = other.begin().await?;
    sqlx::query("SELECT 1 FROM mh_meta WHERE key = 'schema_version' FOR UPDATE").execute(&mut *tx).await?;
    let start = engine_on(e, url, PgOptions::default(), |_| {});
    tokio::pin!(start);
    let mut waited = false;
    for _ in 0..200 {
        if tokio::time::timeout(std::time::Duration::from_millis(50), &mut start).await.is_ok() {
            break;
        }
        let at_the_version = "SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING (pid) WHERE NOT l.granted AND a.query LIKE 'UPDATE mh_meta SET value%')";
        waited = sqlx::query_scalar(at_the_version).fetch_one(&mut c).await?;
        if waited {
            break;
        }
    }
    let mut deleting = sqlx::PgConnection::connect(url).await?;
    let deleting_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut deleting).await?;
    let delete = sqlx::query("DELETE FROM mh_memory WHERE id = $1").bind(going_id).execute(&mut deleting);
    tokio::pin!(delete);
    // (Seen waiting for a lock in the database: one that is only slow has not shown anything.)
    let (mut ended, mut blocked) = (false, false);
    for _ in 0..200 {
        if tokio::time::timeout(std::time::Duration::from_millis(50), &mut delete).await.is_ok() {
            ended = true;
            break;
        }
        let at_a_lock = "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1 AND wait_event_type = 'Lock')";
        blocked = sqlx::query_scalar(at_a_lock).bind(deleting_pid).fetch_one(&mut c).await?;
        if blocked {
            break;
        }
    }
    tx.commit().await?;
    if waited {
        start.await?;
    }
    if !ended {
        delete.await?;
    }
    other.close().await?;
    let orphans: i64 = sqlx::query_scalar("SELECT count(*) FROM mh_deletion_kept WHERE memory_id = $1").bind(going_id).fetch_one(&mut c).await?;
    if !waited || !blocked || orphans != 0 {
        problems.push(format!(
            "a record deleted while the lists are taken over: the start stood at the version {waited}, the delete waited {blocked}, {orphans} rows still name it (0)"
        ));
    }
    let count = "SELECT count(*) FROM mh_deletion_kept WHERE root_id = $1 AND undecided = $2";
    let rows: i64 = sqlx::query_scalar(count).bind(root).bind(false).fetch_one(&mut c).await?;
    let undecided: i64 = sqlx::query_scalar(count).bind(root).bind(true).fetch_one(&mut c).await?;
    let lists: i64 = sqlx::query_scalar("SELECT count(*) FROM mh_meta WHERE key LIKE 'state.deletion.kept.%'").fetch_one(&mut c).await?;
    let reached = e.store.delete(T, root, "bench").await?;
    let left = ids_of(e, "listed").await?;
    if (rows, undecided, lists, reached) != (4, 6, 0, true) || left != other_ids.iter().copied().collect() {
        problems.push(format!("a list of kept ids of an earlier version: {rows} rows taken over (4) and {undecided} undecided (6), {lists} lists left (0), a forget of the root reached them {reached}; {} records left (the 6 others)", left.len()));
    }
    // No request for the root is completed until an operator has decided on each of the six: the first
    // is another record, the others go.
    let request = "INSERT INTO mh_deletion_request (id, tenant, scope, value, actor, requested_at, status, held) VALUES ($1, $2, 'record', $3, 'dpo', now(), 'held', 1)";
    let complete = "UPDATE mh_deletion_request SET status = 'completed', completed_at = now() WHERE id = $1";
    let open = Uuid::new_v4();
    sqlx::query(request).bind(open).bind(T).bind(root.to_string()).execute(&mut c).await?;
    let mut completed = vec![sqlx::query(complete).bind(open).execute(&mut c).await?.rows_affected()];
    for (n, id) in other_ids.iter().enumerate() {
        if n == 0 {
            sqlx::query("DELETE FROM mh_deletion_kept WHERE root_id = $1 AND memory_id = $2").bind(root).bind(id).execute(&mut c).await?;
        } else {
            e.store.delete(T, *id, "bench").await?;
        }
        completed.push(sqlx::query(complete).bind(open).execute(&mut c).await?.rows_affected());
    }
    let spared = e.store.get(T, other_ids[0]).await?.is_some();
    if completed != [0, 0, 0, 0, 0, 0, 1] || !spared {
        problems.push(format!("a request for a record with six undecided ones: completed {completed:?} times with 6, 5, 4, 3, 2, 1 and 0 of them ([0, 0, 0, 0, 0, 0, 1]); the one that is another record is there {spared}"));
    }
    // By a process of the earlier version that still runs. It erases the root and a record between that and
    // the first kept one, from which the second was promoted, and writes the ledger last. A third id of its list is another record's by now.
    let (late_root, late_between) = (Uuid::new_v4(), Uuid::new_v4());
    let late = record(t, "listed-late", MemoryKind::Semantic, words("listed", 6), 0, |m| m.metadata = from(late_between));
    let late_id = late.memory.id;
    let later = record(t, "listed-late", MemoryKind::Semantic, words("listed", 18), 0, |m| m.metadata = from(late_id));
    let reused = record(t, "listed-late", MemoryKind::Semantic, words("listed", 19), 0, |m| m.metadata = from(later_id));
    let (promoted_id, reused_id) = (later.memory.id, reused.memory.id);
    e.store.insert(&[late, later, reused]).await?;
    sqlx::query(kept_row).bind(T).bind(late_id).bind(&kept_detail).execute(&mut c).await?;
    let mut tx = c.begin().await?;
    let ids = json!([late_id, promoted_id, reused_id, Uuid::new_v4()]).to_string();
    sqlx::query(list).bind(format!("state.deletion.kept.{T}.{late_root}")).bind(ids).execute(&mut *tx).await?;
    sqlx::query(ledger).bind(T).bind([late_root, late_between]).execute(&mut *tx).await?;
    tx.commit().await?;
    let decided: i64 = sqlx::query_scalar(count).bind(late_root).bind(false).fetch_one(&mut c).await?;
    let doubtful: Vec<Uuid> = sqlx::query_scalar("SELECT memory_id FROM mh_deletion_kept WHERE root_id = $1 AND undecided").bind(late_root).fetch_all(&mut c).await?;
    // The list goes at the next start. The process that wrote it then finds nothing below the root, but
    // can't complete the request it left open. (That start writes no record whose links are right already.)
    let objects = "SELECT array_agg(xmin::text ORDER BY id) FROM mh_memory WHERE jsonb_typeof(metadata -> 'promoted_from') = 'object'";
    e.store.insert(&[record(t, "listed-keys", MemoryKind::Semantic, words("listed", 17), 0, |m| m.metadata = json!({ "promoted_from": { late_id.to_string(): true } }))]).await?;
    let before: Vec<String> = sqlx::query_scalar(objects).fetch_one(&mut c).await?;
    engine_on(e, url, PgOptions::default(), |_| {}).await?;
    let after: Vec<String> = sqlx::query_scalar(objects).fetch_one(&mut c).await?;
    if before != after {
        problems.push(format!("a start wrote records again whose links were right already: {} of them", before.iter().filter(|x| !after.contains(x)).count()));
    }
    let open = Uuid::new_v4();
    sqlx::query(request).bind(open).bind(T).bind(late_root.to_string()).execute(&mut c).await?;
    let early = sqlx::query(complete).bind(open).execute(&mut c).await?.rows_affected();
    let reached = e.store.delete(T, late_root, "bench").await? && e.store.get(T, late_id).await?.is_none() && e.store.get(T, promoted_id).await?.is_none();
    let spared = e.store.get(T, reused_id).await?.is_some();
    let doubted = sqlx::query(complete).bind(open).execute(&mut c).await?.rows_affected();
    // An operator has looked: it is another record.
    sqlx::query("DELETE FROM mh_deletion_kept WHERE root_id = $1 AND undecided").bind(late_root).execute(&mut c).await?;
    let done = sqlx::query(complete).bind(open).execute(&mut c).await?.rows_affected();
    if decided != 2 || doubtful != [reused_id] || !reached || !spared || (early, doubted, done) != (0, 0, 1) {
        problems.push(format!(
            "a list of kept ids written after the upgrade: {decided} rows taken into the table (2) and {} undecided (1), a forget of the root reached both records {reached} and left another one {spared}; the request was completed {early} times before that (0), {doubted} while one was undecided (0) and {done} after (1)",
            doubtful.len()
        ));
    }
    c.close().await?;
    Ok(())
}

/// TR-DB-03: what a connection that did not come through the service can read.
pub(crate) async fn rls_bypass(base: &Engine) -> Outcome {
    only_postgres(base, "row-level security is a feature of the Postgres store; a Lite database is one file with one writer, opened by the service alone")?;
    let scratch = Scratch::create(base, "g22rls").await?;
    let result = rls_scenario(base, &scratch.url, PgOptions { row_level_security: true, episodic_partitions: false }).await;
    scratch.drop().await?;
    result
}

/// TR-DB-03 with TR-DB-04: the policies on a memory table that is partitioned by month.
pub(crate) async fn rls_partitions(base: &Engine) -> Outcome {
    only_postgres(base, "row-level security and monthly partitions are features of the Postgres store")?;
    let order = Scratch::create(base, "g39order").await?;
    let result = secured_partitions(base, &order.url).await;
    crate::gov2_checks::with_cleanup(result, [order.drop().await])
}

/// Reads tables as a role that does not own them, on a connection of its own. A login that may
/// create no role reads them itself, without the service scope, if the policies bind it.
async fn probe(url: &str, tenant: &str, tables: &[String], bypass: bool) -> anyhow::Result<(Vec<(i64, i64)>, bool)> {
    use sqlx::Connection;
    let mut c = sqlx::PgConnection::connect(url).await?;
    let role = format!("mh_probe_{}", &Uuid::new_v4().simple().to_string()[..12]);
    let other_role = match sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE ROLE {role} NOLOGIN"))).execute(&mut c).await {
        Ok(_) => true,
        Err(e) if bypass => anyhow::bail!("this login bypasses the policies and can create no role that they bind: {e}"),
        Err(_) => false,
    };
    let read = async {
        if other_role {
            let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("GRANT {role} TO CURRENT_USER"))).execute(&mut c).await;
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("GRANT SELECT ON ALL TABLES IN SCHEMA public TO {role}; SET ROLE {role}"))).execute(&mut c).await?;
        }
        // The service scope is the owner's: another role that names it gets nothing by it.
        let scope = if other_role { "service" } else { "" };
        sqlx::query("SELECT set_config('memhouse.scope', $1, false), set_config('memhouse.tenant', $2, false)").bind(scope).bind(tenant).execute(&mut c).await?;
        let mut out = vec![];
        for t in tables {
            out.push(sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT count(*), count(*) FILTER (WHERE tenant <> $1) FROM {t}"))).bind(tenant).fetch_one(&mut c).await?);
        }
        anyhow::Ok(out)
    }
    .await;
    // The role must not outlive the reading, whatever came of it.
    let dropped = match other_role {
        true => sqlx::raw_sql(sqlx::AssertSqlSafe(format!("RESET ROLE; DROP OWNED BY {role}; DROP ROLE {role}"))).execute(&mut c).await.map(|_| ()),
        false => Ok(()),
    };
    let _ = c.close().await;
    let read = read?;
    dropped.map_err(|e| anyhow::anyhow!("the probe role {role} could not be dropped: {e}"))?;
    Ok((read, other_role))
}

async fn secured_partitions(base: &Engine, url: &str) -> Outcome {
    let mut problems = vec![];
    let e = engine_on(base, url, PgOptions { row_level_security: true, episodic_partitions: false }, |_| {}).await?;
    let t = template(&e).await?;
    let bypass = e.store.rls_status().await?.unwrap_or_default()["service_role_bypasses"] == true;
    let rounds = |n: usize, tenant: &str, age: i64| -> Vec<NewMemory> {
        (0..2).map(|i| record(&t, "rlsp:rounds", MemoryKind::Episodic, words(&format!("rlsp-{tenant}"), n + i), age, |m| m.tenant = tenant.into())).collect()
    };
    e.store.insert(&rounds(0, T, 0)).await?;
    e.store.insert(&rounds(0, "other", 0)).await?;
    drop(e);

    // The table is converted, and the first partitions are made, by a process whose own option for
    // the policies is off: they stay in place, so they must hold there too. (A login the policies
    // bind reads nothing without the option, so there the process has it, and this part shows
    // nothing about a process without it.)
    let e = engine_on(base, url, PgOptions { row_level_security: !bypass, episodic_partitions: true }, |_| {}).await?;
    // One month with rows of both tenants, one with this tenant's alone.
    e.store.insert(&rounds(2, T, 70)).await?;
    e.store.insert(&rounds(2, "other", 70)).await?;
    e.store.insert(&rounds(4, T, 140)).await?;
    let mut tables = vec!["mh_memory".to_string(), "mh_memory_rest".to_string()];
    tables.extend(e.store.episodic_partitions().await?.unwrap_or_default());
    if tables.len() != 4 {
        problems.push(format!("rounds of two months are in {} partitions (2 expected)", tables.len() - 2));
    }
    let mut other_role = true;
    // The template record is in the table too.
    for (tenant, want) in [("", [0, 0, 0, 0]), (T, [7, 3, 2, 2]), ("other", [4, 2, 0, 2])] {
        let got;
        (got, other_role) = probe(url, tenant, &tables, bypass).await?;
        if got.iter().map(|g| g.0).ne(want) || got.iter().any(|g| g.1 != 0) {
            problems.push(format!("a direct connection for tenant {tenant:?} read {got:?} (rows, of another tenant) of {tables:?}; {want:?} and 0 expected"));
        }
    }
    drop(e);

    // Both options on: nothing is missing, and retention drops the month that is this tenant's
    // alone and leaves the other tenant's rows in the month they share.
    let both = PgOptions { row_level_security: true, episodic_partitions: true };
    let e = engine_on(base, url, both, |_| {}).await?;
    let status = e.store.rls_status().await?.unwrap_or_default();
    if status["enabled_on_every_memory_table"] != true {
        problems.push(format!("the policies are not on every memory table and partition: {}", status["tables"]));
    }
    let pass = e.store.purge(T, &PurgeSpec::older_than(MemoryKind::Episodic, 30)).await?;
    let months = e.store.episodic_partitions().await?.unwrap_or_default();
    let (left, _) = probe(url, "other", &["mh_memory".to_string()], bypass).await?;
    if (pass.partitions_dropped, pass.records, months.len()) != (1, 4, 1) || left != [(4, 0)] {
        problems.push(format!(
            "retention under the policies: {} partitions dropped (1), {} records removed (4), {} partitions left (1), the other tenant has {left:?} (4 rows)",
            pass.partitions_dropped,
            pass.records,
            months.len()
        ));
    }
    drop(e);

    // Everything `rls_bypass` asks of a plain table, of a partitioned one: a service the policies
    // bind writes to partitions, makes them and drops them.
    let whole = Scratch::create(base, "g39both").await?;
    let result = async {
        // The first start, which installs the policies, needs no more than one connection.
        let first = open_store_with(&whole.url, 1, both).await?;
        first.migrate(DIM, ID).await.map_err(|e| anyhow::anyhow!("a first start with a pool of one connection: {e:#}"))?;
        drop(first);
        rls_scenario(base, &whole.url, both).await
    }
    .await;
    let (works, summary, detail) = crate::gov2_checks::with_cleanup(result, [whole.drop().await])?;
    if !works {
        problems.push(format!("the scenario of rls_bypass on a partitioned table: {detail}"));
    }
    let as_whom = match (bypass, other_role) {
        (true, _) => "by a process without the option",
        (false, true) => "by a process with the option (this login needs it)",
        (false, false) => "by a process with the option (this login needs it, and reads as itself: it can create no other role)",
    };
    verdict(
        problems,
        format!("converted {as_whom}, with the policies on: 0 rows read without a tenant from the table and its {} partitions, each tenant only its own; 1 month dropped, the shared one kept; on a partitioned table, {summary}", tables.len() - 1),
        &detail,
    )
}

async fn rls_scenario(base: &Engine, url: &str, options: PgOptions) -> Outcome {
    use sqlx::Connection;
    let e = engine_on(base, url, options, |_| {}).await?;
    let other = engine_on(base, url, options, |c| c.memory.tenant = "other".into()).await?;
    let mut problems = vec![];
    let (a, b) = ("rls:a", "rls:b");
    for (i, subject) in [a, a, b].iter().enumerate() {
        e.remember(remember(subject, &format!("Tenant one notes {}", words("rls", i)))).await?;
    }
    other.remember(remember(a, &format!("Tenant two notes {}", words("rls-other", 0)))).await?;
    // The service works as before, each tenant within its own rows.
    let mine = e.recall(RecallRequest { subject: Some(a.into()), query: format!("tenant notes {}", words("rls", 0)), k: Some(10), ..Default::default() }).await?;
    let theirs = other.recall(RecallRequest { subject: Some(a.into()), query: format!("tenant notes {}", words("rls", 0)), k: Some(10), ..Default::default() }).await?;
    if mine.hits.is_empty() || mine.hits.iter().any(|h| h.memory.tenant != T) || theirs.hits.len() != 1 || theirs.hits.iter().any(|h| h.memory.tenant != "other") {
        problems.push(format!(
            "through the service: {} hits for the tenant (its own expected), {} for the other tenant (1 of its own expected)",
            mine.hits.len(),
            theirs.hits.len()
        ));
    }
    let status = e.store.rls_status().await?.unwrap_or_default();
    if status["enabled_on_every_memory_table"] != true {
        problems.push(format!("row-level security is not enabled and forced with a policy on every memory table: {}", status["tables"]));
    }
    let bypass = status["service_role_bypasses"] == true;

    // A direct connection: not the service's pool, so nothing has set its session settings.
    let mut c = sqlx::PgConnection::connect(url).await?;
    // One row of the consolidation table for every event of the subjects above, as the owner writes it.
    sqlx::raw_sql(
        "BEGIN; SELECT set_config('memhouse.scope', 'service', true); \
         INSERT INTO mh_consolidation (tenant, source_id, subject, reason, at) SELECT tenant, id, subject, 'forgotten', now() FROM mh_memory WHERE subject LIKE 'rls:%'; COMMIT;",
    )
    .execute(&mut c)
    .await?;
    let role = format!("mh_probe_{}", &Uuid::new_v4().simple().to_string()[..12]);
    let other_role = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE ROLE {role} NOLOGIN"))).execute(&mut c).await.is_ok();
    if other_role {
        // Creating a role does not always allow switching to it (Postgres 16: a role that is
        // not a superuser needs a membership with SET): asked for, and needless for a superuser.
        let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("GRANT {role} TO CURRENT_USER"))).execute(&mut c).await;
        let set = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("GRANT SELECT, INSERT ON ALL TABLES IN SCHEMA public TO {role}; SET ROLE {role}"))).execute(&mut c).await;
        if let Err(e) = set {
            // The role must not outlive a setup that failed.
            let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("RESET ROLE; DROP OWNED BY {role}; DROP ROLE {role}"))).execute(&mut c).await;
            anyhow::bail!("the probe role could be created but not used: {e}");
        }
    } else if bypass {
        anyhow::bail!("the check needs either the right to create a role or a service role that row-level security binds; this role bypasses it and can create none");
    }
    let outcome = async {
        let mut problems = vec![];
        let tables = [
            "mh_memory",
            "mh_structured",
            "mh_code_ref",
            "mh_link",
            "mh_recall",
            "mh_intake",
            "mh_request_key",
            "mh_enrich_job",
            "mh_consolidation",
            "mh_embed_cache",
            "mh_llm_cache",
        ];
        let mut seen = 0i64;
        for t in tables {
            seen += sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {t}"))).fetch_one(&mut c).await?;
        }
        if seen != 0 {
            problems.push(format!("a connection without session settings read {seen} rows of the memory tables"));
        }
        let set = "SELECT set_config('memhouse.scope', $1, false), set_config('memhouse.tenant', $2, false), set_config('memhouse.subject', $3, false)";
        sqlx::query(set).bind("").bind(T).bind("").execute(&mut c).await?;
        let (all, foreign): (i64, i64) = sqlx::query_as("SELECT count(*), count(*) FILTER (WHERE tenant <> 'default') FROM mh_memory").fetch_one(&mut c).await?;
        if all != 3 || foreign != 0 {
            problems.push(format!("narrowed to one tenant, a statement without a filter read {all} rows (3 expected), {foreign} of another tenant"));
        }
        sqlx::query(set).bind("").bind(T).bind("rls:a").execute(&mut c).await?;
        let (in_subject, outside): (i64, i64) = sqlx::query_as("SELECT count(*), count(*) FILTER (WHERE subject <> 'rls:a') FROM mh_memory").fetch_one(&mut c).await?;
        if in_subject != 2 || outside != 0 {
            problems.push(format!("narrowed to one subject, a statement without a filter read {in_subject} rows (2 expected), {outside} of another subject"));
        }
        let marks: (i64, i64) =
            sqlx::query_as("SELECT count(*), count(*) FILTER (WHERE tenant <> 'default' OR subject <> 'rls:a') FROM mh_consolidation").fetch_one(&mut c).await?;
        if marks != (2, 0) {
            problems.push(format!("narrowed to one subject, a statement read {} rows of the consolidation table (2 expected), {} of another subject or tenant", marks.0, marks.1));
        }
        // Writing another tenant's row is refused by the same policy.
        let insert = sqlx::query(
            "INSERT INTO mh_memory (id, tenant, subject, kind, status, content, content_hash, valid_from, source) \
             VALUES (gen_random_uuid(), 'other', 'rls:a', 'semantic', 'committed', 'planted', 'planted', now(), 'probe')",
        )
        .execute(&mut c)
        .await;
        if !insert.as_ref().err().is_some_and(|e| e.to_string().contains("row-level security")) {
            problems.push(format!("a row of another tenant was written from a session narrowed to one tenant: {:?}", insert.map(|r| r.rows_affected())));
        }
        // The service scope is the table owner's: another role that names it reads nothing.
        sqlx::query(set).bind("service").bind("").bind("").execute(&mut c).await?;
        let as_service: i64 = sqlx::query_scalar("SELECT count(*) FROM mh_memory").fetch_one(&mut c).await?;
        if other_role && as_service != 0 {
            problems.push(format!("a role that does not own the tables took the service scope and read {as_service} rows"));
        }
        anyhow::Ok(problems)
    }
    .await;
    if other_role {
        let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("RESET ROLE; REVOKE ALL ON ALL TABLES IN SCHEMA public FROM {role}; DROP ROLE {role}"))).execute(&mut c).await;
    }
    let _ = c.close().await;
    problems.extend(outcome?);

    // The service as an ordinary role: one that owns the tables through membership and is
    // neither a superuser nor exempt from row-level security, so the policies bind every
    // statement it runs. Everything the service does must still work, on the session settings
    // it sets itself.
    let mut bound = "not run: this role cannot create one".to_string();
    if !bypass {
        // The login the suite runs as is itself bound by the policies: the service is run as
        // it is, with no role to create (which such a login may not be allowed to grant).
        match service_as_bound_role(base, url, options).await {
            Ok((p, summary)) => {
                problems.extend(p);
                bound = summary;
            }
            Err(e) => problems.push(format!("the service as the login the policies bind: {e:#}")),
        }
    } else if other_role {
        let svc = format!("mh_svc_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let mut admin = sqlx::PgConnection::connect(url).await?;
        // The role, and its membership in the owner (through which it owns the tables). The
        // reverse membership would be a circle, so none is granted: a role that may not switch
        // to the new one fails at the connection below, which is reported, and the role is
        // dropped either way.
        let setup = async {
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE ROLE {svc} NOLOGIN"))).execute(&mut admin).await?;
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DO $$ BEGIN EXECUTE format('GRANT %I TO {svc}', current_user); END $$;"))).execute(&mut admin).await?;
            anyhow::Ok(())
        }
        .await;
        // The session takes the role as it starts: every statement of the pool runs as it.
        let svc_url = format!("{url}{}options=-c%20role%3D{svc}", if url.contains('?') { '&' } else { '?' });
        let setup_failed = setup.is_err();
        let outcome = match setup {
            Ok(()) => service_as_bound_role(base, &svc_url, options).await,
            Err(e) => Err(e.context("the service role could not be set up")),
        };
        // A role whose setup failed was never used and owns nothing: it is dropped as it is
        // (the revoke below needs the right the grant lacked). A role that cannot be dropped
        // is left in the cluster, and that is said.
        let cleanup = if setup_failed {
            format!("DROP ROLE IF EXISTS {svc}")
        } else {
            format!("DO $$ BEGIN EXECUTE format('REVOKE %I FROM {svc}', current_user); END $$; DROP OWNED BY {svc}; DROP ROLE {svc}")
        };
        if let Err(e) = sqlx::raw_sql(sqlx::AssertSqlSafe(cleanup)).execute(&mut admin).await {
            problems.push(format!("the role {svc} made for this check could not be removed: {e}"));
        }
        let _ = admin.close().await;
        match outcome {
            Ok((p, summary)) => {
                problems.extend(p);
                bound = summary;
            }
            Err(e) => problems.push(format!("the service as a role the policies bind: {e:#}")),
        }
    }

    // With the policies in force the service still deletes and purges within its tenant.
    let erased = e.forget_by(ForgetRequest { subject: Some(b.into()), actor: Some("dpo".into()), ..Default::default() }).await?;
    e.retention_run(Default::default()).await?;
    let untouched = other.list(None, Some(a.into()), None, 10, 0, true).await?.len();
    if erased.deleted != 1 || untouched != 1 {
        problems.push(format!("with row-level security on, an erasure deleted {} records (1 expected) and the other tenant has {untouched} (1 expected)", erased.deleted));
    }
    verdict(
        problems,
        format!(
            "direct connection {}: 0 rows without session settings, 3 of 4 with the tenant's, 2 with the subject's, 0 of another tenant; a foreign row refused; the service as a role the policies bind: {bound}",
            if other_role { "as a role that does not own the tables" } else { "as the service's own role" }
        ),
        if bypass {
            "policies are enabled and forced on every memory table; this database's own service role is a superuser (or has BYPASSRLS), which no policy binds, so the service was also run as an ordinary role"
        } else {
            "policies are enabled and forced on every memory table and bind the service's own role too"
        },
    )
}

/// The service's own work on a connection the policies bind: writes, recall, reads, a hold, a
/// deletion with its certificate, retention. Returns what went wrong and a summary.
async fn service_as_bound_role(base: &Engine, url: &str, options: PgOptions) -> anyhow::Result<(Vec<String>, String)> {
    use sqlx::Connection;
    let mut problems = vec![];
    let s = engine_on(base, url, options, |c| c.governance.episodic_retention_days = 30).await?;
    let status = s.store.rls_status().await?.unwrap_or_default();
    if status["service_role_bypasses"] != false || status["enabled_on_every_memory_table"] != true {
        problems.push(format!("the role is not bound by the policies: {}", status["service_role"]));
    }
    // The same role without the service's session settings reads nothing: the policies do bind it.
    let mut c = sqlx::PgConnection::connect(url).await?;
    let unset: i64 = sqlx::query_scalar("SELECT count(*) FROM mh_memory").fetch_one(&mut c).await?;
    let _ = c.close().await;
    // The consolidation job, whose table is behind the policies too (MEM-06).
    let summarised = crate::consolidation_checks::under_row_level_security(base, url, options).await?;
    if summarised != (1, 0, 0) {
        problems.push(format!(
            "bound by the policies: {} summaries after a consolidation pass, {} of a withdrawn source, {} changes to another tenant's records and links; expected 1, 0 and 0",
            summarised.0, summarised.1, summarised.2
        ));
    }
    let subject = "rls:bound";
    let mut ids = vec![];
    for i in 0..3 {
        ids.push(s.remember(remember(subject, &format!("The bound service notes {}", words("rls-bound", i)))).await?.id);
    }
    let rounds = s
        .ingest(IngestRequest {
            subject: Some(subject.into()),
            session_id: Some("bound".into()),
            messages: (0..2)
                .map(|i| Message { role: if i == 0 { "user".into() } else { "assistant".into() }, content: words("rls-bound-round", i), timestamp: None, id: None })
                .collect(),
            actor: Some("bench".into()),
            wait: true,
            ..Default::default()
        })
        .await?;
    let recalled =
        s.recall(RecallRequest { subject: Some(subject.into()), query: format!("the bound service notes {}", words("rls-bound", 0)), k: Some(10), ..Default::default() }).await?;
    let listed = ids_of(&s, subject).await?.len();
    let got = s.store.get(T, ids[0]).await?.is_some();
    if unset != 0 || !recalled.hits.iter().any(|h| h.memory.id == ids[0]) || listed != 3 + rounds.ids.len() || !got {
        problems.push(format!(
            "bound by the policies: {unset} rows read without session settings (0 expected); recall found the record: {}; {listed} records listed ({} expected); read by id: {got}",
            recalled.hits.iter().any(|h| h.memory.id == ids[0]),
            3 + rounds.ids.len()
        ));
    }
    let hold = s.hold_place(T, "subject", subject, "matter 2026-22", "counsel").await?;
    let held = s.forget_by(ForgetRequest { id: Some(ids[1]), actor: Some("dpo".into()), ..Default::default() }).await?;
    let (_, resumed, _) = s.hold_release(T, hold.id, "counsel").await?;
    // Retention under the policies: a round past its 30 days goes, a fresh one stays. (A
    // policy filters a deletion without an error, so "complete" alone would say nothing.)
    let t = template(&s).await?;
    let (aged, fresh) =
        (record(&t, "rls:rounds", MemoryKind::Episodic, words("rls-aged", 0), 90, |_| {}), record(&t, "rls:rounds", MemoryKind::Episodic, words("rls-fresh", 0), 0, |_| {}));
    let (aged_id, fresh_id) = (aged.memory.id, fresh.memory.id);
    s.store.insert(&[aged, fresh]).await?;
    let pass = s.retention_run(Default::default()).await?;
    let after_retention = ids_of(&s, "rls:rounds").await?;
    if after_retention.contains(&aged_id) || !after_retention.contains(&fresh_id) || pass.purged != 1 {
        problems.push(format!(
            "bound by the policies, retention purged {} records (1 expected): the round past its retention is {}, the fresh one {}",
            pass.purged,
            if after_retention.contains(&aged_id) { "still there" } else { "gone" },
            if after_retention.contains(&fresh_id) { "kept" } else { "gone" }
        ));
    }
    let erased = s.forget_by(ForgetRequest { subject: Some(subject.into()), actor: Some("dpo".into()), ..Default::default() }).await?;
    let cert = match erased.deletion_id {
        Some(id) => s.deletion(T, id).await?.certificate,
        None => None,
    };
    let left = ids_of(&s, subject).await?.len();
    let (events, broken) = s.store.audit_verify().await?;
    if (held.deleted, held.held) != (0, 1) || resumed.len() != 1 || !pass.complete || left != 0 || !cert.as_ref().is_some_and(|c| c.verified) || broken.is_some() {
        problems.push(format!(
            "bound by the policies: a held forget answered ({}, {}) ((0, 1) expected), {} deletions resumed (1), retention complete {}, {left} records left after erasure (0), certificate verified {:?}, audit chain broken at {broken:?} of {events}",
            held.deleted,
            held.held,
            resumed.len(),
            pass.complete,
            cert.map(|c| c.verified)
        ));
    }
    Ok((problems, format!("writes, recall, reads, a hold, {} deletions with certificates and a retention pass all work; 0 rows without the session settings", 1 + resumed.len())))
}

/// TR-DB-04: conversion in place, partitions by month, retention by drop.
pub(crate) async fn episodic_partitions(base: &Engine) -> Outcome {
    only_postgres(base, "monthly partitions are a feature of the Postgres store; the Lite store keeps one file and purges by row")?;
    let scratch = Scratch::create(base, "g22part").await?;
    let result = partition_scenario(base, &scratch.url).await;
    scratch.drop().await?;
    result
}

async fn partition_scenario(base: &Engine, url: &str) -> Outcome {
    let mut problems = vec![];
    // A database as it is before the option is turned on, with records of both sorts.
    let plain = engine_on(base, url, PgOptions::default(), |_| {}).await?;
    let t = template(&plain).await?;
    let (facts, legacy) = ("part:facts", "part:legacy");
    let mut order = remember(facts, &format!("Order 77 holds {}", words("part-order", 0)));
    order.structured = Some(Structured { record_type: "order".into(), attrs: json!({ "order_id": "77" }) });
    let order = plain.remember(order).await?.id;
    let mut before = vec![record(&t, facts, MemoryKind::Semantic, words("part", 0), 0, |_| {})];
    for i in 0..2 {
        before.push(record(&t, legacy, MemoryKind::Episodic, words("part-legacy", i), 200, |_| {}));
    }
    plain.store.insert(&before).await?;
    if plain.store.episodic_partitions().await?.is_some() {
        problems.push("the memory table is partitioned before the option was turned on".into());
    }
    let held_before: HashSet<Uuid> = ids_of(&plain, facts).await?.union(&ids_of(&plain, legacy).await?).copied().collect();
    drop(plain);

    // Turned on: the next start converts the table in place.
    let options = PgOptions { row_level_security: false, episodic_partitions: true };
    let e = engine_on(base, url, options, |_| {}).await?;
    let held_after: HashSet<Uuid> = ids_of(&e, facts).await?.union(&ids_of(&e, legacy).await?).copied().collect();
    if e.store.episodic_partitions().await? != Some(vec![]) || held_after != held_before {
        problems.push(format!(
            "after the conversion: partitions {:?} (none yet expected), {} of {} records still there",
            e.store.episodic_partitions().await?,
            held_after.len(),
            held_before.len()
        ));
    }
    let found = e.recall(RecallRequest { subject: Some(facts.into()), query: format!("order 77 holds {}", words("part-order", 0)), k: Some(5), ..Default::default() }).await?;
    if !found.hits.iter().any(|h| h.memory.id == order) {
        problems.push("a record written before the conversion is not recalled after it".into());
    }

    // Episodic memory of three months, one row of it under a legal hold.
    let (ep, held) = ("part:rounds", "part:held");
    let mut rows = vec![];
    for i in 0..3 {
        rows.push(record(&t, ep, MemoryKind::Episodic, words("part-old", i), 110, |_| {}));
        rows.push(record(&t, ep, MemoryKind::Episodic, words("part-mid", i), 70, |_| {}));
    }
    rows[0].structured = Some(Structured { record_type: "call".into(), attrs: json!({ "minutes": 12 }) });
    let with_structured = rows[0].memory.id;
    let fact = derived(&t, ep, rows[0].memory.id, words("part-fact", 0));
    let fact_id = fact.memory.id;
    // One time for both, so that they are in one month's partition whenever this runs.
    let fresh_at = chrono::SubsecRound::trunc_subsecs(Utc::now(), 6);
    let fresh: Vec<NewMemory> = (0..2).map(|i| record(&t, ep, MemoryKind::Episodic, words("part-new", i), 0, |m| (m.created_at, m.valid_from) = (fresh_at, fresh_at))).collect();
    let fresh_ids: Vec<Uuid> = fresh.iter().map(|r| r.memory.id).collect();
    let held_row = record(&t, held, MemoryKind::Episodic, words("part-held", 0), 70, |_| {});
    let held_id = held_row.memory.id;
    let old_ids: Vec<Uuid> = rows.iter().map(|r| r.memory.id).collect();
    e.store.insert(&rows).await?;
    e.store.insert(&fresh).await?;
    e.store.insert(&[fact, held_row]).await?;
    let months = e.store.episodic_partitions().await?.unwrap_or_default();
    if months.len() != 3 {
        problems.push(format!("episodic memory of three months is in {} partitions: {months:?}", months.len()));
    }
    let hold = e.hold_place(T, "subject", held, "matter 2026-20", "counsel").await?;
    let db = raw(url).await?;
    let structured = |id: Uuid| {
        let db = db.clone();
        async move { db.count(same("SELECT count(*) FROM mh_structured WHERE memory_id = $1"), &[id.into()]).await }
    };
    if structured(with_structured).await? != 1 {
        problems.push("the structured form of an episodic record was not stored".into());
    }

    // Retention at 30 days: the oldest month goes whole; the month with the held row is kept
    // and loses its other rows one by one; the rows from before the conversion go by row.
    let pass = e.store.purge(T, &PurgeSpec::older_than(MemoryKind::Episodic, 30)).await?;
    let left = ids_of(&e, ep).await?;
    let after_first = e.store.episodic_partitions().await?.unwrap_or_default();
    let ledger = e.store.ledger_export().await?;
    let ledgered = old_ids.iter().filter(|id| ledger.iter().any(|l| l.scope == "retention" && l.memory_id == Some(**id))).count();
    if pass.partitions_dropped != 1 || pass.records != 9 || pass.held != 1 || after_first.len() != 2 {
        problems.push(format!("the first pass: {} partitions dropped (1 expected), {} records removed (9: six rounds, their fact, two from before the conversion), {} held (1), {} partitions left (2)", pass.partitions_dropped, pass.records, pass.held, after_first.len()));
    }
    if old_ids.iter().any(|id| left.contains(id)) || left.contains(&fact_id) || !fresh_ids.iter().all(|id| left.contains(id)) || ledgered != old_ids.len() {
        problems.push(format!(
            "after the first pass: old rounds left {}, their fact left {}, this month's rounds kept {}, {ledgered} of {} in the ledger",
            old_ids.iter().filter(|id| left.contains(id)).count(),
            left.contains(&fact_id),
            fresh_ids.iter().filter(|id| left.contains(id)).count(),
            old_ids.len()
        ));
    }
    if structured(with_structured).await? != 0 || !ids_of(&e, legacy).await?.is_empty() || !ids_of(&e, held).await?.contains(&held_id) || ids_of(&e, facts).await?.len() != 2 {
        problems.push(
            "after the first pass: the structured form of a dropped round is left, a round from before the conversion is left, the held round is gone, or a fact was touched"
                .into(),
        );
    }
    // Released: the month it kept is dropped by the next pass.
    e.hold_release(T, hold.id, "counsel").await?;
    let second = e.store.purge(T, &PurgeSpec::older_than(MemoryKind::Episodic, 30)).await?;
    let after_second = e.store.episodic_partitions().await?.unwrap_or_default();
    if second.partitions_dropped != 1 || second.records != 1 || after_second.len() != 1 || !ids_of(&e, held).await?.is_empty() {
        problems.push(format!(
            "after the release: {} partitions dropped (1 expected), {} records (1), {} partitions left (1: this month's)",
            second.partitions_dropped,
            second.records,
            after_second.len()
        ));
    }
    // What the foreign keys did before the conversion still happens: a record's structured form goes with it.
    e.forget(None, order, Some("dpo".into())).await?;
    if structured(order).await? != 0 {
        problems.push("the structured form of a deleted record is left (the cascade the foreign key gave)".into());
    }
    // Recall reads every partition.
    let recent = e.recall(RecallRequest { subject: Some(ep.into()), query: words("part-new", 0), k: Some(5), ..Default::default() }).await?;
    if !recent.hits.iter().any(|h| h.memory.id == fresh_ids[0]) {
        problems.push("a round in a monthly partition is not recalled".into());
    }
    db.close().await;
    verdict(
        problems,
        format!(
            "3 months of rounds → {} + {} partitions dropped whole, {} records and derived facts removed, {ledgered} ledger rows; the held month kept until release",
            pass.partitions_dropped,
            second.partitions_dropped,
            pass.records + second.records
        ),
        "the table is converted without moving or losing a row; a due month is dropped with its cascade and ledger rows in one transaction; a month with a held row is kept",
    )
}

/// GOV-12: anchors outside the database.
pub(crate) async fn audit_anchor(base: &Engine, url: String) -> Outcome {
    let e = engine_on(base, &url, PgOptions::default(), |_| {}).await?;
    let dir = TempDir::new("anchors")?;
    let file = dir.0.join("anchors.jsonl");
    let mut problems = vec![];
    for i in 0..3 {
        e.remember(remember("anchor:s", &format!("Before the first anchor {}", words("anchor", i)))).await?;
    }
    let first = ops::anchor_to(&e, &file, "bench").await?;
    for i in 3..6 {
        e.remember(remember("anchor:s", &format!("Before the second anchor {}", words("anchor", i)))).await?;
    }
    let second = ops::anchor_to(&e, &file, "bench").await?;
    let anchors = ops::read_anchors(&file)?;
    let checks = e.anchors_check(&anchors).await?;
    if anchors.len() != 2 || checks.iter().any(|c| c.result != "match") || second.event_id <= first.event_id || events(&e, "audit.anchor").await?.len() != 2 {
        problems.push(format!("two anchors of an untouched log: {:?}", checks.iter().map(|c| c.result).collect::<Vec<_>>()));
    }
    // Someone who can write the table removes what followed the first anchor and continues the
    // chain from there: every hash is consistent again, so the chain alone shows nothing.
    let db = raw(&url).await?;
    let removed = db.execute(same("DELETE FROM mh_audit WHERE id > $1"), &[first.event_id.into()]).await?;
    db.close().await;
    for i in 0..2 {
        e.store.audit("intruder", "memory.write", T, Some("anchor:s"), None, json!({ "kind": "semantic", "n": i })).await?;
    }
    let (n, broken) = e.store.audit_verify().await?;
    let after = e.anchors_check(&anchors).await?;
    let results: Vec<&str> = after.iter().map(|c| c.result).collect();
    if broken.is_some() {
        problems.push(format!("the rewritten chain does not verify (event {broken:?} of {n}): the scenario needs a rewrite the chain cannot show"));
    }
    if removed == 0 || results.first() != Some(&"match") || results.get(1) == Some(&"match") || results.len() != 2 {
        problems.push(format!("after the rewrite ({removed} events removed) the anchors read {results:?}; the first should match and the second should not"));
    }
    if let Some(first) = anchors.first() {
        let mut foreign = first.clone();
        foreign.instance = Uuid::new_v4().to_string();
        let probe = e.anchors_check(&[foreign]).await?;
        if probe.len() != 1 || probe[0].result != "other_instance" {
            problems.push("an anchor of another installation was compared with this one's log".into());
        }
    }
    verdict(
        problems,
        format!("2 anchors, then {removed} events removed and the chain continued: the chain verifies ({n} events), the anchors read {results:?}"),
        "the anchors match an untouched log; a rewrite that leaves the chain consistent is exposed by the anchor taken before it",
    )
}

/// What a receiver took in, with when.
type Received = Arc<Mutex<Vec<(chrono::DateTime<Utc>, String)>>>;

/// A syslog receiver: one message per line.
async fn syslog_sink(listener: tokio::net::TcpListener, into: Received) {
    // The connections' readers belong to the listener: stopping it stops them too, so none
    // adds to what was received after the receiver is "down".
    let mut handlers = tokio::task::JoinSet::new();
    loop {
        let accepted = tokio::select! {
            a = listener.accept() => a,
            Some(_) = handlers.join_next(), if !handlers.is_empty() => continue,
        };
        let Ok((mut stream, _)) = accepted else { return };
        let into = into.clone();
        handlers.spawn(async move {
            let mut text = String::new();
            let _ = stream.read_to_string(&mut text).await;
            let at = Utc::now();
            into.lock().unwrap().extend(text.lines().filter(|l| !l.is_empty()).map(|l| (at, l.to_string())));
        });
    }
}

/// What a collector refuses: a request whose body holds this text is answered 400 and not kept.
type Refused = Arc<Mutex<Option<String>>>;

/// An OTLP/HTTP collector: takes the body of each request and answers 200, or 400 for a body
/// it was told to refuse.
async fn otlp_sink(listener: tokio::net::TcpListener, into: Received, refused: Refused) {
    let mut handlers = tokio::task::JoinSet::new();
    loop {
        let accepted = tokio::select! {
            a = listener.accept() => a,
            Some(_) = handlers.join_next(), if !handlers.is_empty() => continue,
        };
        let Ok((mut stream, _)) = accepted else { return };
        let into = into.clone();
        let refused = refused.lock().unwrap().clone();
        handlers.spawn(async move {
            let mut buf = vec![];
            let mut chunk = [0u8; 8192];
            let (mut head_end, mut length) = (None, 0usize);
            loop {
                if let Some(end) = head_end {
                    if buf.len() >= end + length {
                        break;
                    }
                }
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
                if head_end.is_none() {
                    if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        head_end = Some(at + 4);
                        let head = String::from_utf8_lossy(&buf[..at]).to_ascii_lowercase();
                        length = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                    }
                }
            }
            if let Some(end) = head_end {
                let body = String::from_utf8_lossy(&buf[end..(end + length).min(buf.len())]).to_string();
                if refused.is_some_and(|r| body.contains(&r)) {
                    let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
                    let _ = stream.shutdown().await;
                    return;
                }
                into.lock().unwrap().push((Utc::now(), body));
            }
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}").await;
            let _ = stream.shutdown().await;
        });
    }
}

/// A receiver's task, stopped when the check leaves, whichever way it leaves.
struct Stop(tokio::task::JoinHandle<()>);

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The audit ids in the log records a collector took, in the order it took them.
fn otlp_ids(bodies: &[(chrono::DateTime<Utc>, String)]) -> anyhow::Result<Vec<i64>> {
    let mut ids = vec![];
    for (_, body) in bodies {
        let v: serde_json::Value = serde_json::from_str(body)?;
        // Every record of the request, in whichever resource and scope it is.
        let records = v["resourceLogs"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|r| r["scopeLogs"].as_array().into_iter().flatten())
            .flat_map(|s| s["logRecords"].as_array().into_iter().flatten());
        for r in records {
            // Exactly one audit id that reads as one: a record without it is not passed over.
            let found: Vec<Option<i64>> = r["attributes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|a| a["key"] == "memhouse.audit.id")
                .map(|a| a["value"]["intValue"].as_str().and_then(|s| s.parse::<i64>().ok()))
                .collect();
            match found[..] {
                [Some(id)] => ids.push(id),
                _ => anyhow::bail!("a log record at the collector does not carry exactly one valid memhouse.audit.id"),
            }
        }
    }
    Ok(ids)
}

/// Wait until a receiver has taken at least `n` events, or five seconds: the exporter returns
/// once it has sent, which may be before a receiver's task has read to the end.
async fn received(count: impl Fn() -> usize, n: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while count() < n && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

fn external_ids(lines: &[(chrono::DateTime<Utc>, String)]) -> Vec<i64> {
    lines.iter().filter_map(|(_, l)| l.split("externalId=").nth(1)?.split(' ').next()?.parse().ok()).collect()
}

/// GOV-15: the export to both receivers, its delay, its order, and a receiver that is down.
pub(crate) async fn siem_export(base: &Engine, url: String) -> Outcome {
    use memhouse_server::siem::Exporter;
    let e = engine_on(base, &url, PgOptions::default(), |_| {}).await?;
    let mut problems = vec![];
    let syslog = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let otlp = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let (syslog_addr, otlp_addr) = (syslog.local_addr()?, otlp.local_addr()?);
    let (lines, bodies): (Received, Received) = Default::default();
    let mut syslog_task = Stop(tokio::spawn(syslog_sink(syslog, lines.clone())));
    let refused: Refused = Default::default();
    let _otlp_task = Stop(tokio::spawn(otlp_sink(otlp, bodies.clone(), refused.clone())));
    let cfg = memhouse_core::config::SiemConfig {
        syslog: format!("tcp://{syslog_addr}"),
        otlp_endpoint: format!("http://{otlp_addr}"),
        interval_secs: 1,
        batch: 50,
        ..Default::default()
    };
    let exporter = Exporter::with(e.store.clone(), cfg.clone(), "memhouse");
    // The export starts with what is written from now on.
    let start = exporter.pass().await?;
    let head = e.store.audit_head().await?.map_or(0, |h| h.id);
    if !start.leader || !start.sent.is_empty() {
        problems.push(format!("the first pass sent {:?} (nothing expected: the export starts at the head)", start.sent));
    }
    // A marker in every memory's text: it must reach neither receiver.
    let marker = format!("zebra{}", &Uuid::new_v4().simple().to_string()[..10]);
    for i in 0..120 {
        e.remember(remember("siem:s", &format!("{marker} {}", words("siem", i)))).await?;
    }
    let written = e.store.audit_after(head, 100_000).await?;
    let pass = exporter.pass().await?;
    let want: Vec<i64> = written.iter().map(|a| a.id).collect();
    received(|| lines.lock().unwrap().len(), want.len()).await;
    received(|| otlp_ids(&bodies.lock().unwrap()).map_or(0, |i| i.len()), want.len()).await;
    let got_lines = lines.lock().unwrap().clone();
    let got_bodies = bodies.lock().unwrap().clone();
    let syslog_ids = external_ids(&got_lines);
    let otlp_first = otlp_ids(&got_bodies)?;
    // Batches go over separate connections, and a receiver may finish reading a later one
    // first: what is compared is that each event arrived, once.
    let sorted = |mut v: Vec<i64>| {
        v.sort_unstable();
        v
    };
    if sorted(syslog_ids.clone()) != want || sorted(otlp_first.clone()) != want || want.len() < 120 {
        problems.push(format!("{} events written; the syslog receiver has {} and the collector {} (each once expected)", want.len(), syslog_ids.len(), otlp_first.len()));
    }
    if !got_lines.iter().all(|(_, l)| l.starts_with("<110>1 ") && l.contains("CEF:0|MemHouse|memhouse|")) {
        problems.push("a syslog message is not an RFC 5424 line carrying CEF".into());
    }
    // The delay of each event: from its being written to its being taken by the receiver.
    let at_of: std::collections::HashMap<i64, chrono::DateTime<Utc>> = written.iter().map(|a| (a.id, a.at)).collect();
    let delays: Vec<i64> = got_lines.iter().zip(&syslog_ids).filter_map(|((at, _), id)| at_of.get(id).map(|w| (*at - *w).num_milliseconds())).collect();
    let worst = delays.iter().copied().max().unwrap_or(0);
    let late = delays.iter().filter(|d| **d > 60_000).count();
    if late > 0 || pass.max_delay_ms > 60_000 {
        problems.push(format!("{late} events reached the receiver more than 60 s after they were written (worst {worst} ms)"));
    }
    if got_lines.iter().any(|(_, l)| l.contains(&marker)) || got_bodies.iter().any(|(_, b)| b.contains(&marker)) {
        problems.push("memory content reached a receiver".into());
    }
    let idle = exporter.pass().await?;
    if !idle.sent.is_empty() {
        problems.push(format!("a pass with nothing new sent {:?}", idle.sent));
    }
    // A second replica stands by while the first holds the export.
    let standby = Exporter::with(e.store.clone(), cfg.clone(), "memhouse").pass().await?;
    if standby.leader {
        problems.push("two exporters exported at once".into());
    }
    // The syslog receiver goes down: its events wait, the collector still gets its own.
    syslog_task.0.abort();
    let _ = (&mut syslog_task.0).await;
    for i in 0..5 {
        e.remember(remember("siem:s", &format!("{marker} {}", words("siem-down", i)))).await?;
    }
    let down = exporter.pass().await?;
    if !down.errors.iter().any(|x| x.starts_with("syslog")) || down.sent.contains_key("syslog") || !down.sent.contains_key("otlp") {
        problems.push(format!("with the syslog receiver down: sent {:?}, errors {:?}", down.sent, down.errors));
    }
    let syslog = tokio::net::TcpListener::bind(syslog_addr).await?;
    let _syslog_task = Stop(tokio::spawn(syslog_sink(syslog, lines.clone())));
    let up = exporter.pass().await?;
    let all: Vec<i64> = e.store.audit_after(head, 100_000).await?.iter().map(|a| a.id).collect();
    received(|| lines.lock().unwrap().len(), all.len()).await;
    received(|| otlp_ids(&bodies.lock().unwrap()).map_or(0, |i| i.len()), all.len()).await;
    let final_ids = sorted(external_ids(&lines.lock().unwrap()));
    // The collector too: what it took during and after the outage, each event once.
    let final_otlp = sorted(otlp_ids(&bodies.lock().unwrap())?);
    if final_ids != all || final_otlp != all || !up.errors.is_empty() {
        problems.push(format!(
            "after the receiver came back: {} of {} events at the syslog receiver and {} at the collector, errors {:?} (every event once at each expected)",
            final_ids.len(),
            all.len(),
            final_otlp.len(),
            up.errors
        ));
    }
    // The collector refuses one event for good (HTTP 400 for any request that holds it): the
    // batch is split around it, that one event is skipped and named, every other one arrives.
    for i in 0..9 {
        e.remember(remember("siem:s", &format!("{marker} {}", words("siem-refused", i)))).await?;
    }
    let tail: Vec<i64> = e.store.audit_after(*all.last().unwrap_or(&head), 100_000).await?.iter().map(|a| a.id).collect();
    let bad = tail.get(tail.len() / 2).copied().unwrap_or(0);
    *refused.lock().unwrap() = Some(format!("\"intValue\":\"{bad}\""));
    let split = exporter.pass().await?;
    *refused.lock().unwrap() = None;
    let kept: Vec<i64> = tail.iter().copied().filter(|i| *i != bad).collect();
    received(|| otlp_ids(&bodies.lock().unwrap()).map_or(0, |i| i.len()), all.len() + kept.len()).await;
    // Everything the collector took since the start: every earlier event once, the tail without
    // the refused one, and nothing sent again.
    // The syslog receiver refuses nothing: it has every earlier event and the whole tail, once.
    received(|| lines.lock().unwrap().len(), all.len() + tail.len()).await;
    let syslog_all = sorted(external_ids(&lines.lock().unwrap()));
    if syslog_all != sorted(all.iter().chain(tail.iter()).copied().collect()) {
        problems.push(format!("while the collector refused one event the syslog receiver has {} events ({} expected, each once)", syslog_all.len(), all.len() + tail.len()));
    }
    let otlp_all = sorted(otlp_ids(&bodies.lock().unwrap())?);
    let want_all = sorted(all.iter().chain(kept.iter()).copied().collect());
    let otlp_tail: Vec<i64> = otlp_all.iter().copied().filter(|i| tail.contains(i)).collect();
    let after = exporter.pass().await?;
    if tail.len() < 9
        || otlp_all != want_all
        || split.skipped != 1
        || !split.errors.iter().any(|x| x.contains(&format!("audit event {bad} ")))
        || !after.sent.is_empty()
        || !after.errors.is_empty()
    {
        problems.push(format!(
            "with one event refused by the collector: {} of the {} others arrived, {} skipped, errors {:?}; the next pass sent {:?} (all the others once, one skipped and named, nothing sent again expected)",
            otlp_tail.len(),
            kept.len(),
            split.skipped,
            split.errors,
            after.sent
        ));
    }
    verdict(
        problems,
        format!(
            "{} events to syslog (CEF) and OTLP: 100% within 60 s (worst {worst} ms, target 99.9%); {} more after an outage, none lost or repeated; of {} with one the collector refuses, {} arrived and 1 was skipped and named",
            want.len(),
            all.len() - want.len(),
            tail.len(),
            otlp_tail.len()
        ),
        "each event once at both receivers, read from the log in order, no memory content; one replica exports at a time; a receiver that is detectably down delays its events, which arrive when it is back; an event a collector refuses for good is skipped and named, and does not hold back the ones after it",
    )
}

/// GOV-16: the bundle and its mapping.
pub(crate) async fn evidence_export(base: &Engine, url: String) -> Outcome {
    let e = engine_on(base, &url, PgOptions::default(), |_| {}).await?;
    let dir = TempDir::new("evidence")?;
    let mut problems = vec![];
    // Something for each kind of evidence: a principal with a key, memories, a deletion, a hold.
    e.principal_put(T, "agent:evidence-bot", &memhouse_core::admin::PrincipalRequest { subjects: vec!["*".into()], ..Default::default() }, "bench").await?;
    let (key, secret) = e.key_create(T, "agent:evidence-bot", None, None, "bench", None).await?;
    let marker = format!("zebra{}", &Uuid::new_v4().simple().to_string()[..10]);
    for i in 0..3 {
        e.remember(remember("evidence:s", &format!("{marker} {}", words("evidence", i)))).await?;
    }
    e.forget_by(ForgetRequest { subject: Some("evidence:s".into()), actor: Some("dpo".into()), ..Default::default() }).await?;
    e.remember(remember("evidence:kept", &format!("{marker} {}", words("evidence", 9)))).await?;
    e.hold_place(T, "subject", "evidence:kept", "matter 2026-21", "counsel").await?;
    let out = dir.0.join("bundle");
    let manifest = ops::evidence_export(&e, &out, None, "bench").await?;
    let read = |name: &str| std::fs::read_to_string(out.join(name)).unwrap_or_default();
    // The manifest a reader of the bundle has is the one on disk: the files are checked
    // against it, and it is scanned with them.
    let manifest_text = read("manifest.json");
    let returned = manifest;
    let manifest: ops::EvidenceManifest = serde_json::from_str(&manifest_text)?;
    if manifest.files.iter().map(|f| (&f.file, &f.sha256, f.bytes)).collect::<Vec<_>>() != returned.files.iter().map(|f| (&f.file, &f.sha256, f.bytes)).collect::<Vec<_>>()
        || manifest.export != returned.export
        || manifest.export.is_empty()
    {
        problems.push("manifest.json on disk is not the manifest the export returned".into());
    }
    let mut everything = manifest_text.clone();
    for f in &manifest.files {
        let text = read(&f.file);
        if text.len() < 3 || hex::encode(<sha2::Sha256 as sha2::Digest>::digest(text.as_bytes())) != f.sha256 || text.len() as u64 != f.bytes {
            problems.push(format!("{} is empty or does not match its checksum in the manifest", f.file));
        }
        everything.push_str(&text);
    }
    let on_disk: serde_json::Value = serde_json::from_str(&read("manifest.json"))?;
    if on_disk["files"].as_array().map(|f| f.len()) != Some(manifest.files.len()) || on_disk["format"] != "memhouse.evidence" {
        problems.push("manifest.json does not list the bundle's files".into());
    }
    // Every control: both frameworks, and evidence files that are in the bundle.
    let controls: serde_json::Value = serde_json::from_str(&read("controls.json"))?;
    let listed = controls["controls"].as_array().cloned().unwrap_or_default();
    let mut without = vec![];
    for c in evidence::CONTROLS {
        let entry = listed.iter().find(|l| l["id"] == c.id);
        let files = entry.and_then(|l| l["evidence"].as_array()).cloned().unwrap_or_default();
        let complete = !files.is_empty()
            && files.iter().all(|f| f["sha256"].as_str().is_some_and(|s| manifest.files.iter().any(|m| Some(m.file.as_str()) == f["file"].as_str() && m.sha256 == s)))
            // Both mappings, and exactly the product's: not any non-empty list.
            && entry.is_some_and(|l| {
                let listed = |k: &str| l[k].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<std::collections::BTreeSet<_>>());
                let (soc2, iso): (std::collections::BTreeSet<&str>, std::collections::BTreeSet<&str>) = (c.soc2.iter().copied().collect(), c.iso27001.iter().copied().collect());
                !soc2.is_empty() && !iso.is_empty() && listed("soc2") == Some(soc2) && listed("iso27001") == Some(iso)
            });
        if !complete {
            without.push(c.id);
        }
    }
    if !without.is_empty() || listed.len() != evidence::CONTROLS.len() {
        problems.push(format!("controls without evidence in the bundle, or without both mappings: {without:?}"));
    }
    // What the evidence says of this installation.
    let chain: serde_json::Value = serde_json::from_str(&read("audit-chain.json"))?;
    let deletions: serde_json::Value = serde_json::from_str(&read("deletions.json"))?;
    let holds: serde_json::Value = serde_json::from_str(&read("legal-holds.json"))?;
    let access: serde_json::Value = serde_json::from_str(&read("access.json"))?;
    if chain["verified"]["intact"] != true
        || deletions["completed"] != 1
        || holds["active"] != 1
        || !access["keys"].as_array().is_some_and(|k| k.iter().any(|x| x["id"] == json!(key.id)))
    {
        problems.push(format!(
            "the evidence does not show the installation's state: chain intact {}, {} deletions completed, {} active holds, the key listed {}",
            chain["verified"]["intact"], deletions["completed"], holds["active"], access["keys"]
        ));
    }
    // No content, no key and no hash of a key.
    for (what, value) in [("memory content", marker.as_str()), ("a key", secret.as_str()), ("the hash of a key's secret", key.hash.as_str())] {
        if everything.contains(value) {
            problems.push(format!("the bundle holds {what}"));
        }
    }
    if events(&e, "evidence.export").await?.len() != 1 {
        problems.push("the export is not in the audit log".into());
    }
    if ops::evidence_export(&e, &out, None, "bench").await.is_ok() {
        problems.push("a second export was written over the first".into());
    }
    verdict(
        problems,
        format!("{} controls mapped to SOC 2 and ISO 27001, {} evidence files; {} controls without evidence", evidence::CONTROLS.len(), manifest.files.len(), without.len()),
        "every mapped control has evidence files in the bundle, each with its checksum; the bundle holds no memory content, key or key hash",
    )
}

/// A card number that passes the Luhn check, in one of the ways people write them.
fn card(rng: &mut impl Rng) -> String {
    let mut digits: Vec<u32> = (0..15).map(|i| if i == 0 { rng.random_range(3..7) } else { rng.random_range(0..10) }).collect();
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, d)| {
            if i % 2 == 0 {
                let x = d * 2;
                if x > 9 {
                    x - 9
                } else {
                    x
                }
            } else {
                *d
            }
        })
        .sum();
    digits.push((10 - sum % 10) % 10);
    let s: String = digits.iter().map(|d| char::from_digit(*d, 10).unwrap()).collect();
    match rng.random_range(0..3) {
        0 => s,
        1 => [&s[0..4], &s[4..8], &s[8..12], &s[12..16]].join(" "),
        _ => [&s[0..4], &s[4..8], &s[8..12], &s[12..16]].join("-"),
    }
}

fn pick(rng: &mut impl Rng, alphabet: &[u8], n: usize) -> String {
    (0..n).map(|_| alphabet[rng.random_range(0..alphabet.len())] as char).collect()
}

const ALNUM: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const UPPER_DIGIT: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const DIGITS: &[u8] = b"0123456789";

/// A credential in one of the shapes the gate knows. Made at run time: no literal in the source.
fn credential(rng: &mut impl Rng) -> String {
    match rng.random_range(0..4) {
        0 => format!("sk-{}", pick(rng, ALNUM, 32)),
        1 => format!("AKIA{}", pick(rng, UPPER_DIGIT, 16)),
        2 => format!("ghp_{}", pick(rng, ALNUM, 36)),
        _ => format!("eyJ{}.{}.{}", pick(rng, ALNUM, 24), pick(rng, ALNUM, 32), pick(rng, ALNUM, 28)),
    }
}

fn national_id(rng: &mut impl Rng) -> String {
    format!("{}-{}-{}", pick(rng, DIGITS, 3), pick(rng, DIGITS, 2), pick(rng, DIGITS, 4))
}

fn account(rng: &mut impl Rng) -> String {
    let country = ["DE", "FR", "GB", "NL", "ES", "IT"][rng.random_range(0..6)];
    let groups: Vec<String> = (0..rng.random_range(4..6)).map(|_| pick(rng, DIGITS, 4)).collect();
    let spaced = rng.random_bool(0.5);
    format!("{country}{}{}{}", pick(rng, DIGITS, 2), if spaced { " " } else { "" }, groups.join(if spaced { " " } else { "" }))
}

/// GOV-05: the labelled set, storage, and the three actions.
pub(crate) async fn pii_actions(base: &Engine, url: String) -> Outcome {
    let e = engine_on(base, &url, PgOptions::default(), |_| {}).await?;
    let mut problems = vec![];
    let mut rng = rand::rngs::StdRng::seed_from_u64(22);
    let frames = ["Please note {} for the renewal", "The customer gave {} on the call", "On file: {}.", "Use {} when the invoice is issued", "Reference {} was read out twice"];
    // 2,000 labelled items: 500 of each Must category (credentials, account numbers as cards
    // and IBANs, national ids).
    let mut items: Vec<(&str, String, String)> = vec![];
    for i in 0..2000 {
        let (category, value) = match i % 4 {
            0 => ("secret", credential(&mut rng)),
            1 => ("card", card(&mut rng)),
            2 => ("ssn", national_id(&mut rng)),
            _ => ("iban", account(&mut rng)),
        };
        items.push((category, frames[i % frames.len()].replace("{}", &value), value));
    }
    let categories = e.cfg.governance.redact.clone();
    let mut missed: std::collections::BTreeMap<&str, usize> = Default::default();
    for (category, text, value) in &items {
        let (out, found) = memhouse_core::gate::redact_text(text, &categories);
        if out.contains(value.as_str()) || found.is_empty() {
            *missed.entry(category).or_default() += 1;
        }
    }
    let total_missed: usize = missed.values().sum();
    let recall = 100.0 * (items.len() - total_missed) as f64 / items.len() as f64;
    if recall < 98.0 {
        problems.push(format!("{total_missed} of {} labelled items were not detected ({recall:.2}%, at least 98% required): {missed:?}", items.len()));
    }
    // Look-alikes that must stay: order numbers that fail the Luhn check, dates, versions.
    let mut false_hits = 0;
    for i in 0..300 {
        let benign = match i % 3 {
            0 => "Order 1234567890123 shipped".to_string(),
            1 => format!("The call is on 2026-{:02}-{:02} at 14:30", 1 + i % 12, 1 + i % 28),
            _ => format!("Release {}.{}.{} fixed ticket {}", i % 9, i % 20, i % 50, 40_000 + i),
        };
        if !memhouse_core::gate::redact_text(&benign, &categories).1.is_empty() {
            false_hits += 1;
        }
    }
    if false_hits > 3 {
        problems.push(format!("{false_hits} of 300 benign look-alikes were redacted"));
    }
    // Storage: a sample through the write path; no value is anywhere as written.
    // Fifty of each category, so each one's values go through the write path.
    let sample: Vec<&(&str, String, String)> = ["secret", "card", "ssn", "iban"].iter().flat_map(|c| items.iter().filter(move |i| i.0 == *c).take(50)).collect();
    for (i, (_, text, _)) in sample.iter().enumerate() {
        e.remember(remember("pii:set", &format!("{text} ({})", words("pii", i)))).await?;
    }
    let db = raw(&url).await?;
    let mut stored = db.texts(same("SELECT content FROM mh_memory"), &[]).await?;
    stored.extend(db.texts(same("SELECT detail FROM mh_audit"), &[]).await?);
    stored.extend(db.texts(Sql::each("SELECT coalesce(payload::text, '') FROM mh_intake", "SELECT coalesce(payload, '') FROM mh_intake"), &[]).await?);
    db.close().await;
    let everything = stored.join("\n");
    let unredacted = sample.iter().filter(|(_, _, value)| everything.contains(value.as_str())).count();
    if unredacted > 0 {
        problems.push(format!("{unredacted} of {} sampled items are stored as written", sample.len()));
    }

    // The action of a category: mask keeps the last four characters, reject refuses the write.
    let mut cfg = (*e.cfg).clone();
    cfg.governance.actions = [("card".to_string(), RedactAction::Mask), ("ssn".to_string(), RedactAction::Reject)].into_iter().collect();
    cfg.check_floor()?;
    let strict = e.clone().reconfigure(cfg.clone());
    let masked = strict.remember(remember("pii:actions", "Card on file is 4111 1111 1111 1111, contact via ticket only")).await?;
    let content = strict.store.get(T, masked.id).await?.map(|m| m.content).unwrap_or_default();
    if !content.contains("[MASKED:card:1111]") || content.contains("4111 1111") || !masked.redactions.iter().any(|r| r == "card") {
        problems.push(format!("a masked card is stored as {content:?} (redactions {:?})", masked.redactions));
    }
    if memhouse_core::gate::redact_text(&content, &strict.policy_for(T).await?.policy.redaction.rules()).0 != content {
        problems.push("masking is not idempotent".into());
    }
    let before = ids_of(&strict, "pii:actions").await?.len();
    let refused = strict.remember(remember("pii:actions", "Her number is 123-45-6789, she said")).await;
    let after = ids_of(&strict, "pii:actions").await?.len();
    let invalid = refused.as_ref().err().map(|x| (memhouse_core::error::code_of(x) == memhouse_core::error::ErrorCode::InvalidRequest, x.to_string().contains("123-45-6789")));
    if invalid != Some((true, false)) || after != before {
        problems.push(format!(
            "a write holding a rejected category: {:?} (an invalid_request that does not repeat the value expected), {} records stored",
            refused.map(|r| r.status),
            after - before
        ));
    }
    // A secret is never masked; a policy may make an action stricter, never looser.
    let mut bad = cfg.clone();
    bad.governance.actions.insert("secret".into(), RedactAction::Mask);
    let looser = memhouse_core::policy::parse_spec("name = \"looser\"\n[scope]\ntenant = \"default\"\n[redaction.actions]\nssn = \"redact\"")?;
    let stricter = memhouse_core::policy::parse_spec("name = \"stricter\"\n[scope]\ntenant = \"default\"\n[redaction.actions]\ncard = \"reject\"\nemail = \"redact\"")?;
    let loosened = memhouse_core::policy::compile(&looser, &cfg, T, None).err().is_some_and(|v| v.iter().any(|x| x.path == "redaction.actions" && x.rule == "PR-1"));
    let tightened = memhouse_core::policy::compile(&stricter, &cfg, T, Some(1));
    let rules = tightened.as_ref().map(|p| p.policy.redaction.rules()).unwrap_or_default();
    if bad.check_floor().is_ok() || !loosened || !(rules.contains(&"card:reject".to_string()) && rules.contains(&"email".to_string()) && rules.contains(&"ssn:reject".to_string()))
    {
        problems.push(format!("a masked secret accepted: {}; a looser policy refused: {loosened}; a stricter policy compiles to {rules:?}", bad.check_floor().is_ok()));
    }
    verdict(
        problems,
        format!("{} of {} labelled items detected ({recall:.2}%), {unredacted} of {} sampled items stored as written, {false_hits} of 300 look-alikes redacted", items.len() - total_missed, items.len(), sample.len()),
        "detection at or above 98% with nothing stored as written; mask keeps the last four characters, reject refuses the write without repeating the value, a secret cannot be masked, a policy can only tighten",
    )
}

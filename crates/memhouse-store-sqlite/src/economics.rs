// SPDX-License-Identifier: Apache-2.0
//! The usage meter and tenant budgets on the Lite store (G25, schema v15; ECON-01, ECON-06).
//! The tables are in `schema::DDL`. Every write is one immediate transaction: the file has
//! one writer at a time, whichever process it is, so a reservation's decision and its row
//! are one step.

use crate::records::audit_in;
use crate::util::*;
use crate::SqliteStore;
use chrono::{DateTime, Utc};
use memhouse_core::economics::{
    decide, expired_audit, late_audit, BudgetChange, BudgetPeriod, Limit, Mark, ReserveOutcome, ReserveRequest, Settlement, StorageSample, TenantBudget, UsageDelta,
};
use memhouse_core::intake::AuditEntry;
use rusqlite::{params, Connection, Row, TransactionBehavior};
use uuid::Uuid;

fn audit(c: &Connection, tenant: &str, a: &AuditEntry) -> anyhow::Result<()> {
    audit_in(c, &a.actor, &a.action, tenant, a.subject.as_deref(), a.memory_id, &a.detail)
}

fn budget_of(r: &Row) -> anyhow::Result<TenantBudget> {
    let limit = |mode: &str, cap: &str| -> anyhow::Result<Limit> { Limit::stored(&r.get::<_, String>(mode)?, r.get::<_, Option<i64>>(cap)?) };
    Ok(TenantBudget {
        tenant: r.get("tenant")?,
        spend: limit("spend_mode", "spend_cap_micro_usd")?,
        records: limit("records_mode", "records_cap")?,
        bytes: limit("bytes_mode", "bytes_cap")?,
        updated_at: at(r.get("updated_at")?),
        updated_by: r.get("updated_by")?,
        reason: r.get("reason")?,
    })
}

fn period_of(r: &Row) -> anyhow::Result<BudgetPeriod> {
    Ok(BudgetPeriod {
        tenant: r.get("tenant")?,
        period_start: at(r.get("period_start")?),
        period_end: at(r.get("period_end")?),
        spent_micro_usd: r.get("spent_micro_usd")?,
        expired_micro_usd: r.get("expired_micro_usd")?,
        reserved_micro_usd: 0,
        calls: r.get("calls")?,
        unpriced_calls: r.get("unpriced_calls")?,
        failed_calls: r.get("failed_calls")?,
        refused_calls: r.get("refused_calls")?,
        soft_at: opt_at(r, "soft_at")?,
        deferred_at: opt_at(r, "deferred_at")?,
        lowered_at: opt_at(r, "lowered_at")?,
        capped_at: opt_at(r, "capped_at")?,
        quota_at: opt_at(r, "quota_at")?,
    })
}

fn cap_of(l: Limit) -> anyhow::Result<Option<i64>> {
    l.cap().map(|c| i64::try_from(c).map_err(|_| anyhow::anyhow!("a budget limit of {c} is too large to store"))).transpose()
}

/// A period row with the sum of its open reservations, read in one statement.
const PERIOD_WITH_RESERVED: &str = "SELECT p.*, (SELECT coalesce(sum(r.amount_micro_usd), 0) FROM mh_budget_reservation r \
     WHERE r.tenant = p.tenant AND r.period_start = p.period_start AND r.lapsed_at IS NULL) AS reserved_micro_usd FROM mh_budget_period p";

fn period_with_reserved(r: &Row) -> anyhow::Result<BudgetPeriod> {
    Ok(BudgetPeriod { reserved_micro_usd: r.get("reserved_micro_usd")?, ..period_of(r)? })
}

/// The tenant's period row, created when it is not there.
fn period_in(c: &Connection, tenant: &str, start: DateTime<Utc>, end: DateTime<Utc>) -> anyhow::Result<BudgetPeriod> {
    exec(
        c,
        "INSERT INTO mh_budget_period (tenant, period_start, period_end) VALUES (?1, ?2, ?3) ON CONFLICT (tenant, period_start) DO NOTHING",
        params![tenant, us(start), us(end)],
    )?;
    first(c, "SELECT * FROM mh_budget_period WHERE tenant = ?1 AND period_start = ?2", params![tenant, us(start)], period_of)?
        .ok_or_else(|| anyhow::anyhow!("the tenant's budget period row could not be read back"))
}

/// Set a mark's column. The column name is one of [`Mark::column`]'s constants.
fn set_mark(c: &Connection, tenant: &str, start: DateTime<Utc>, mark: Mark, when: DateTime<Utc>) -> anyhow::Result<bool> {
    let column = mark.column();
    Ok(exec(c, &format!("UPDATE mh_budget_period SET {column} = ?3 WHERE tenant = ?1 AND period_start = ?2 AND {column} IS NULL"), params![tenant, us(start), us(when)])? > 0)
}

impl SqliteStore {
    pub(crate) fn usage_add_rows(&self, rows: &[UsageDelta], storage: &[StorageSample]) -> anyhow::Result<()> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for r in rows {
            exec(
                &tx,
                "INSERT INTO mh_usage (tenant, principal, bucket, metric, name, detail, value) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                 ON CONFLICT (tenant, principal, bucket, metric, name, detail) DO UPDATE SET value = value + excluded.value",
                params![r.tenant, r.principal, us(r.bucket), r.metric, r.name, r.detail, r.value],
            )?;
        }
        for s in storage {
            exec(
                &tx,
                "INSERT INTO mh_usage_storage (tenant, bucket, records, bytes, sampled_at) VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT (tenant, bucket) DO UPDATE SET records = excluded.records, bytes = excluded.bytes, sampled_at = excluded.sampled_at \
                 WHERE mh_usage_storage.sampled_at <= excluded.sampled_at",
                params![s.tenant, us(s.bucket), s.records, s.bytes, us(s.sampled_at)],
            )?;
        }
        Ok(tx.commit()?)
    }

    pub(crate) fn usage_read(&self, tenant: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> anyhow::Result<Vec<UsageDelta>> {
        rows(
            &self.read(),
            "SELECT tenant, principal, bucket, metric, name, detail, value FROM mh_usage WHERE tenant = ?1 AND bucket >= ?2 AND bucket < ?3 ORDER BY principal, bucket, metric, name, detail",
            params![tenant, us(from), us(to)],
            |r| Ok(UsageDelta { tenant: r.get(0)?, principal: r.get(1)?, bucket: at(r.get(2)?), metric: r.get(3)?, name: r.get(4)?, detail: r.get(5)?, value: r.get(6)? }),
        )
    }

    pub(crate) fn usage_sum_read(&self, tenant: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> anyhow::Result<Vec<UsageDelta>> {
        rows(
            &self.read(),
            "SELECT principal, metric, name, detail, sum(value) FROM mh_usage WHERE tenant = ?1 AND bucket >= ?2 AND bucket < ?3 GROUP BY 1, 2, 3, 4 ORDER BY 1, 2, 3, 4",
            params![tenant, us(from), us(to)],
            |r| Ok(UsageDelta { tenant: tenant.into(), principal: r.get(0)?, bucket: from, metric: r.get(1)?, name: r.get(2)?, detail: r.get(3)?, value: r.get(4)? }),
        )
    }

    pub(crate) fn usage_storage_read(&self, tenant: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> anyhow::Result<Vec<StorageSample>> {
        rows(
            &self.read(),
            "SELECT tenant, bucket, records, bytes, sampled_at FROM mh_usage_storage WHERE tenant = ?1 AND bucket >= ?2 AND bucket < ?3 ORDER BY bucket",
            params![tenant, us(from), us(to)],
            |r| Ok(StorageSample { tenant: r.get(0)?, bucket: at(r.get(1)?), records: r.get(2)?, bytes: r.get(3)?, sampled_at: at(r.get(4)?) }),
        )
    }

    pub(crate) fn usage_first(&self, tenant: &str) -> anyhow::Result<Option<DateTime<Utc>>> {
        Ok(first(&self.read(), "SELECT min(bucket) FROM mh_usage WHERE tenant = ?1", [tenant], |r| Ok(r.get::<_, Option<i64>>(0)?))?.flatten().map(at))
    }

    pub(crate) fn storage_of(&self, tenant: &str) -> anyhow::Result<(i64, i64)> {
        // The bytes of the text as UTF-8, as the other store counts them.
        Ok(first(&self.read(), "SELECT count(*), coalesce(sum(length(CAST(content AS BLOB))), 0) FROM mh_memory WHERE tenant = ?1", [tenant], |r| Ok((r.get(0)?, r.get(1)?)))?
            .unwrap_or((0, 0)))
    }

    pub(crate) fn budget_one(&self, tenant: &str) -> anyhow::Result<Option<TenantBudget>> {
        first(&self.read(), "SELECT * FROM mh_tenant_budget WHERE tenant = ?1", [tenant], budget_of)
    }

    pub(crate) fn budget_all(&self) -> anyhow::Result<Vec<TenantBudget>> {
        rows(&self.read(), "SELECT * FROM mh_tenant_budget ORDER BY tenant", [], budget_of)
    }

    pub(crate) fn budget_change(&self, change: &BudgetChange) -> anyhow::Result<TenantBudget> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Read inside the write transaction: the audit event's "before" is what this replaces.
        let old = first(&tx, "SELECT * FROM mh_tenant_budget WHERE tenant = ?1", [change.tenant.as_str()], budget_of)?;
        let (new, a) = change.apply(old.as_ref());
        exec(
            &tx,
            "INSERT INTO mh_tenant_budget (tenant, spend_mode, spend_cap_micro_usd, records_mode, records_cap, bytes_mode, bytes_cap, updated_at, updated_by, reason) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT (tenant) DO UPDATE SET spend_mode = excluded.spend_mode, spend_cap_micro_usd = excluded.spend_cap_micro_usd, records_mode = excluded.records_mode, \
               records_cap = excluded.records_cap, bytes_mode = excluded.bytes_mode, bytes_cap = excluded.bytes_cap, updated_at = excluded.updated_at, \
               updated_by = excluded.updated_by, reason = excluded.reason",
            params![
                new.tenant,
                new.spend.mode(),
                cap_of(new.spend)?,
                new.records.mode(),
                cap_of(new.records)?,
                new.bytes.mode(),
                cap_of(new.bytes)?,
                us(new.updated_at),
                new.updated_by,
                new.reason
            ],
        )?;
        // A threshold crossed again under the new budget is marked and audited again.
        exec(
            &tx,
            "UPDATE mh_budget_period SET soft_at = NULL, deferred_at = NULL, lowered_at = NULL, capped_at = NULL, quota_at = NULL WHERE tenant = ?1 AND period_start = ?2",
            params![change.tenant, us(change.period_start)],
        )?;
        // The jobs the old limits put back are due now, under the new ones: with the change or
        // not at all.
        exec(
            &tx,
            "UPDATE mh_enrich_job SET run_after = ?2 WHERE tenant = ?1 AND status = 'pending' AND deferred_reason IS NOT NULL AND run_after > ?2",
            params![change.tenant, now()],
        )?;
        audit(&tx, &change.tenant, &a)?;
        tx.commit()?;
        Ok(new)
    }

    pub(crate) fn budget_period_one(&self, tenant: &str, start: DateTime<Utc>) -> anyhow::Result<Option<BudgetPeriod>> {
        first(&self.read(), &format!("{PERIOD_WITH_RESERVED} WHERE p.tenant = ?1 AND p.period_start = ?2"), params![tenant, us(start)], period_with_reserved)
    }

    pub(crate) fn budget_period_all(&self, start: DateTime<Utc>) -> anyhow::Result<Vec<BudgetPeriod>> {
        rows(&self.read(), &format!("{PERIOD_WITH_RESERVED} WHERE p.period_start = ?1 ORDER BY p.tenant"), [us(start)], period_with_reserved)
    }

    pub(crate) fn budget_reserved_sum(&self, tenant: &str, start: DateTime<Utc>) -> anyhow::Result<i64> {
        Ok(first(
            &self.read(),
            "SELECT coalesce(sum(amount_micro_usd), 0) FROM mh_budget_reservation WHERE tenant = ?1 AND period_start = ?2 AND lapsed_at IS NULL",
            params![tenant, us(start)],
            |r| Ok(r.get(0)?),
        )?
        .unwrap_or(0))
    }

    pub(crate) fn budget_take(&self, req: &ReserveRequest) -> anyhow::Result<ReserveOutcome> {
        anyhow::ensure!(req.amount_micro_usd >= 0, "a reservation is not negative");
        let mut c = self.conn();
        // The write lock of the file, taken before anything is read: a second caller, in this
        // process or another, waits here and then reads the first one's reservation.
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // An erasure since the work began: a reservation would bring the tenant's rows back.
        let erased = "SELECT 1 FROM mh_deletion_ledger WHERE tenant = ?1 AND scope = 'tenant' AND at >= ?2 LIMIT 1";
        anyhow::ensure!(first(&tx, erased, params![req.tenant, us(req.began)], |_| Ok(()))?.is_none(), "the tenant was erased after this work began");
        let period = period_in(&tx, &req.tenant, req.period_start, req.period_end)?;
        let budget = first(&tx, "SELECT * FROM mh_tenant_budget WHERE tenant = ?1", [req.tenant.as_str()], budget_of)?;
        let reserved: i64 = first(
            &tx,
            "SELECT coalesce(sum(amount_micro_usd), 0) FROM mh_budget_reservation WHERE tenant = ?1 AND period_start = ?2 AND lapsed_at IS NULL",
            params![req.tenant, us(req.period_start)],
            |r| Ok(r.get(0)?),
        )?
        .unwrap_or(0);
        let d = decide(req, budget.as_ref(), &period, reserved);
        let held = d.granted && req.hold;
        if held {
            exec(
                &tx,
                "INSERT INTO mh_budget_reservation (id, tenant, period_start, amount_micro_usd, purpose, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![req.id.to_string(), req.tenant, us(req.period_start), req.amount_micro_usd, req.purpose, us(req.now), us(req.expires_at)],
            )?;
        } else if !d.granted && req.hold {
            exec(&tx, "UPDATE mh_budget_period SET refused_calls = refused_calls + 1 WHERE tenant = ?1 AND period_start = ?2", params![req.tenant, us(req.period_start)])?;
        }
        let mut marked = vec![];
        for (mark, a) in &d.marks {
            if set_mark(&tx, &req.tenant, req.period_start, *mark, req.now)? {
                audit(&tx, &req.tenant, a)?;
                marked.push(*mark);
            }
        }
        tx.commit()?;
        Ok(ReserveOutcome {
            granted: d.granted,
            refusal: d.refusal,
            cap_micro_usd: d.cap_micro_usd,
            spent_micro_usd: period.spent_micro_usd,
            reserved_micro_usd: reserved + if held { req.amount_micro_usd } else { 0 },
            marked,
            budget_at: budget.map(|b| b.updated_at),
        })
    }

    pub(crate) fn budget_end(&self, id: Uuid, how: Settlement) -> anyhow::Result<bool> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some((tenant, start, amount, lapsed)): Option<(String, i64, i64, bool)> =
            first(&tx, "SELECT tenant, period_start, amount_micro_usd, lapsed_at IS NOT NULL FROM mh_budget_reservation WHERE id = ?1", [id.to_string()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
        else {
            return Ok(false);
        };
        // It had lapsed and was charged in full: that charge is taken back for the real one.
        let undone = if lapsed { amount } else { 0 };
        exec(&tx, "DELETE FROM mh_budget_reservation WHERE id = ?1", [id.to_string()])?;
        // The period it was reserved in, also when that period has ended since.
        let (micro, calls, unpriced, failed) = match how {
            Settlement::Spent { micro_usd, priced } => (micro_usd.max(0), 1i64, (!priced) as i64, 0i64),
            Settlement::Failed => (0, 0, 0, 1),
            Settlement::Unsent => (0, 0, 0, 0),
        };
        let n = exec(
            &tx,
            "UPDATE mh_budget_period SET spent_micro_usd = spent_micro_usd - ?7 + ?3, expired_micro_usd = expired_micro_usd - ?7, calls = calls + ?4, \
             unpriced_calls = unpriced_calls + ?5, failed_calls = failed_calls + ?6 \
             WHERE tenant = ?1 AND period_start = ?2",
            params![tenant, start, micro, calls, unpriced, failed, undone],
        )?;
        anyhow::ensure!(n == 1, "a reservation's period row is missing: the spend was not counted");
        if lapsed {
            audit(&tx, &tenant, &late_audit(at(start), amount, micro))?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub(crate) fn budget_lapse(&self, now: DateTime<Utc>) -> anyhow::Result<u64> {
        // Asked on every flush of every process: the file's write lock is taken only when a
        // reservation has lapsed, or one that did is old enough to go. What is charged is read
        // again under that lock.
        let old = us(now - memhouse_core::economics::LAPSED_KEPT);
        let due = "SELECT 1 FROM mh_budget_reservation WHERE expires_at <= ?1 AND (lapsed_at IS NULL OR lapsed_at <= ?2) LIMIT 1";
        if first(&self.read(), due, [us(now), old], |_| Ok(()))?.is_none() {
            return Ok(0);
        }
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let gone: Vec<(String, i64, i64, i64)> = rows(
            &tx,
            "SELECT tenant, period_start, count(*), sum(amount_micro_usd) FROM mh_budget_reservation WHERE expires_at <= ?1 AND lapsed_at IS NULL GROUP BY 1, 2 ORDER BY 1, 2",
            [us(now)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        let mut total = 0u64;
        for (tenant, start, n, micro) in gone {
            // Charged in full: the call may have been made, and the budget is never under
            // what was spent.
            let changed = exec(
                &tx,
                "UPDATE mh_budget_period SET spent_micro_usd = spent_micro_usd + ?3, expired_micro_usd = expired_micro_usd + ?3 WHERE tenant = ?1 AND period_start = ?2",
                params![tenant, start, micro],
            )?;
            anyhow::ensure!(changed == 1, "a lapsed reservation's period row is missing: nothing was changed");
            exec(
                &tx,
                "UPDATE mh_budget_reservation SET lapsed_at = ?3 WHERE tenant = ?1 AND period_start = ?2 AND expires_at <= ?3 AND lapsed_at IS NULL",
                params![tenant, start, us(now)],
            )?;
            audit(&tx, &tenant, &expired_audit(at(start), n as u64, micro))?;
            total += n as u64;
        }
        exec(&tx, "DELETE FROM mh_budget_reservation WHERE lapsed_at <= ?1", [old])?;
        tx.commit()?;
        Ok(total)
    }

    pub(crate) fn budget_mark_once(&self, tenant: &str, start: DateTime<Utc>, end: DateTime<Utc>, mark: Mark, a: &AuditEntry) -> anyhow::Result<bool> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        period_in(&tx, tenant, start, end)?;
        let set = set_mark(&tx, tenant, start, mark, Utc::now())?;
        if set {
            audit(&tx, tenant, a)?;
        }
        tx.commit()?;
        Ok(set)
    }

    pub(crate) fn enrich_put_back(&self, id: i64, attempt: i32, until: DateTime<Utc>, reason: &str, budget_at: Option<DateTime<Utc>>) -> anyhow::Result<()> {
        // A budget changed since the refusal: the job is tried again now, under the new one.
        exec(
            &self.conn(),
            "UPDATE mh_enrich_job SET status = 'pending', locked_until = NULL, attempts = max(attempts - 1, 0), deferred_reason = ?3, \
               run_after = CASE WHEN (SELECT b.updated_at FROM mh_tenant_budget b WHERE b.tenant = mh_enrich_job.tenant) IS NOT ?4 THEN ?5 ELSE ?2 END \
             WHERE id = ?1 AND status = 'running' AND attempts = ?6",
            params![id, us(until), reason, budget_at.map(us), now(), attempt],
        )?;
        Ok(())
    }
}

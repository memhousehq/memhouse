// SPDX-License-Identifier: Apache-2.0
//! The usage meter and tenant budgets on Postgres (G25, schema v15; ECON-01, ECON-06). Every
//! value from a caller is bound.

use crate::PgStore;
use chrono::{DateTime, Utc};
use memhouse_core::economics::{
    decide, expired_audit, late_audit, BudgetChange, BudgetPeriod, Limit, Mark, ReserveOutcome, ReserveRequest, Settlement, StorageSample, TenantBudget, UsageDelta,
};
use memhouse_core::intake::AuditEntry;
use sqlx::Row;
use uuid::Uuid;

/// Schema v15 (G25). Expand-only: five new tables and one nullable column; nothing a version
/// 15 build reads is changed. None of the tables holds memory content or query text.
///
/// - `mh_usage`: the meter. One row per tenant, principal, hour and counter; a flush adds to
///   `value`. `name` and `detail` say what is counted (an operation and its outcome, a model
///   call's purpose and tier) and are empty for a counter with no further dimension.
/// - `mh_usage_storage`: what a tenant stored when the meter was flushed, one row per hour.
/// - `mh_tenant_budget`: a tenant's own limits. A limit is `default` (the deployment's),
///   `unlimited` or `capped` with its cap; the checks keep a cap and its mode together.
/// - `mh_budget_period`: the tenant's model spend in one period, the counter the cap is
///   enforced against, and when each stage was first reached in it.
/// - `mh_budget_reservation`: the largest cost of a model call in flight. One that lapsed keeps
///   its row for a day (`lapsed_at`), so that a late settlement can put the charge right.
/// - `mh_enrich_job.deferred_reason`: why a job waits (the budget, the storage quota); set
///   when it is put back, cleared when it is claimed again.
pub(crate) const SCHEMA_V15_DDL: &str = r#"
ALTER TABLE mh_enrich_job ADD COLUMN IF NOT EXISTS deferred_reason text;
CREATE TABLE IF NOT EXISTS mh_usage (
  tenant    text NOT NULL,
  principal text NOT NULL,
  bucket    timestamptz NOT NULL,
  metric    text NOT NULL,
  name      text NOT NULL DEFAULT '',
  detail    text NOT NULL DEFAULT '',
  value     bigint NOT NULL DEFAULT 0,
  PRIMARY KEY (tenant, principal, bucket, metric, name, detail)
);
CREATE INDEX IF NOT EXISTS mh_usage_tenant_bucket_idx ON mh_usage (tenant, bucket);
CREATE TABLE IF NOT EXISTS mh_usage_storage (
  tenant     text NOT NULL,
  bucket     timestamptz NOT NULL,
  records    bigint NOT NULL,
  bytes      bigint NOT NULL,
  sampled_at timestamptz NOT NULL,
  PRIMARY KEY (tenant, bucket)
);
CREATE TABLE IF NOT EXISTS mh_tenant_budget (
  tenant              text PRIMARY KEY,
  spend_mode          text NOT NULL CHECK (spend_mode IN ('default', 'unlimited', 'capped')),
  spend_cap_micro_usd bigint CHECK (spend_cap_micro_usd >= 0),
  records_mode        text NOT NULL CHECK (records_mode IN ('default', 'unlimited', 'capped')),
  records_cap         bigint CHECK (records_cap >= 0),
  bytes_mode          text NOT NULL CHECK (bytes_mode IN ('default', 'unlimited', 'capped')),
  bytes_cap           bigint CHECK (bytes_cap >= 0),
  updated_at          timestamptz NOT NULL,
  updated_by          text NOT NULL,
  reason              text NOT NULL,
  CHECK ((spend_mode = 'capped') = (spend_cap_micro_usd IS NOT NULL)),
  CHECK ((records_mode = 'capped') = (records_cap IS NOT NULL)),
  CHECK ((bytes_mode = 'capped') = (bytes_cap IS NOT NULL))
);
CREATE TABLE IF NOT EXISTS mh_budget_period (
  tenant            text NOT NULL,
  period_start      timestamptz NOT NULL,
  period_end        timestamptz NOT NULL,
  spent_micro_usd   bigint NOT NULL DEFAULT 0,
  expired_micro_usd bigint NOT NULL DEFAULT 0,
  calls             bigint NOT NULL DEFAULT 0,
  unpriced_calls    bigint NOT NULL DEFAULT 0,
  failed_calls      bigint NOT NULL DEFAULT 0,
  refused_calls     bigint NOT NULL DEFAULT 0,
  soft_at           timestamptz,
  deferred_at       timestamptz,
  lowered_at        timestamptz,
  capped_at         timestamptz,
  quota_at          timestamptz,
  PRIMARY KEY (tenant, period_start)
);
CREATE TABLE IF NOT EXISTS mh_budget_reservation (
  id               uuid PRIMARY KEY,
  tenant           text NOT NULL,
  period_start     timestamptz NOT NULL,
  amount_micro_usd bigint NOT NULL CHECK (amount_micro_usd >= 0),
  purpose          text NOT NULL,
  created_at       timestamptz NOT NULL,
  expires_at       timestamptz NOT NULL,
  lapsed_at        timestamptz
);
CREATE INDEX IF NOT EXISTS mh_budget_reservation_period_idx ON mh_budget_reservation (tenant, period_start);
CREATE INDEX IF NOT EXISTS mh_budget_reservation_expiry_idx ON mh_budget_reservation (expires_at);
"#;

/// The tenant's lock for its budget row: a change reads the budget and writes it and its
/// audit event with no other change in between.
const BUDGET_LOCK: &str = "SELECT pg_advisory_xact_lock(7270008, hashtext($1))";

fn budget_of(r: &sqlx::postgres::PgRow) -> anyhow::Result<TenantBudget> {
    let limit = |mode: &str, cap: &str| -> anyhow::Result<Limit> { Limit::stored(&r.try_get::<String, _>(mode)?, r.try_get::<Option<i64>, _>(cap)?) };
    Ok(TenantBudget {
        tenant: r.try_get("tenant")?,
        spend: limit("spend_mode", "spend_cap_micro_usd")?,
        records: limit("records_mode", "records_cap")?,
        bytes: limit("bytes_mode", "bytes_cap")?,
        updated_at: r.try_get("updated_at")?,
        updated_by: r.try_get("updated_by")?,
        reason: r.try_get("reason")?,
    })
}

fn period_of(r: &sqlx::postgres::PgRow) -> anyhow::Result<BudgetPeriod> {
    Ok(BudgetPeriod {
        tenant: r.try_get("tenant")?,
        period_start: r.try_get("period_start")?,
        period_end: r.try_get("period_end")?,
        spent_micro_usd: r.try_get("spent_micro_usd")?,
        expired_micro_usd: r.try_get("expired_micro_usd")?,
        reserved_micro_usd: 0,
        calls: r.try_get("calls")?,
        unpriced_calls: r.try_get("unpriced_calls")?,
        failed_calls: r.try_get("failed_calls")?,
        refused_calls: r.try_get("refused_calls")?,
        soft_at: r.try_get("soft_at")?,
        deferred_at: r.try_get("deferred_at")?,
        lowered_at: r.try_get("lowered_at")?,
        capped_at: r.try_get("capped_at")?,
        quota_at: r.try_get("quota_at")?,
    })
}

/// A period row with the sum of its open reservations, read in one statement.
macro_rules! period_with_reserved {
    ($where:literal) => {
        concat!(
            "SELECT p.*, (SELECT coalesce(sum(r.amount_micro_usd), 0)::bigint FROM mh_budget_reservation r \
             WHERE r.tenant = p.tenant AND r.period_start = p.period_start AND r.lapsed_at IS NULL) AS reserved_micro_usd FROM mh_budget_period p ",
            $where
        )
    };
}

fn period_with_reserved(r: &sqlx::postgres::PgRow) -> anyhow::Result<BudgetPeriod> {
    Ok(BudgetPeriod { reserved_micro_usd: r.try_get("reserved_micro_usd")?, ..period_of(r)? })
}

fn cap_of(l: Limit) -> anyhow::Result<Option<i64>> {
    l.cap().map(|c| i64::try_from(c).map_err(|_| anyhow::anyhow!("a budget limit of {c} is too large to store"))).transpose()
}

impl PgStore {
    /// The tenant's period row, created when it is not there, locked until the transaction ends.
    async fn period_locked(tx: &mut sqlx::PgConnection, tenant: &str, start: DateTime<Utc>, end: DateTime<Utc>) -> anyhow::Result<BudgetPeriod> {
        sqlx::query("INSERT INTO mh_budget_period (tenant, period_start, period_end) VALUES ($1, $2, $3) ON CONFLICT (tenant, period_start) DO NOTHING")
            .bind(tenant)
            .bind(start)
            .bind(end)
            .execute(&mut *tx)
            .await?;
        period_of(&sqlx::query("SELECT * FROM mh_budget_period WHERE tenant = $1 AND period_start = $2 FOR UPDATE").bind(tenant).bind(start).fetch_one(&mut *tx).await?)
    }

    /// Set a mark's column. The column name is one of [`Mark::column`]'s constants.
    async fn set_mark(tx: &mut sqlx::PgConnection, tenant: &str, start: DateTime<Utc>, mark: Mark, at: DateTime<Utc>) -> anyhow::Result<bool> {
        let column = mark.column();
        let n = sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE mh_budget_period SET {column} = $3 WHERE tenant = $1 AND period_start = $2 AND {column} IS NULL")))
            .bind(tenant)
            .bind(start)
            .bind(at)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        Ok(n > 0)
    }

    pub(crate) async fn usage_add_rows(&self, rows: &[UsageDelta], storage: &[StorageSample]) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        // As every write of a tenant's rows: whole before the last step of its erasure, or
        // whole after it. In one order, so two flushes cannot wait for each other.
        let mut tenants: Vec<&str> = rows.iter().map(|r| r.tenant.as_str()).chain(storage.iter().map(|s| s.tenant.as_str())).collect();
        tenants.sort();
        tenants.dedup();
        for t in tenants {
            sqlx::query(crate::governance::TENANT_ERASE_SHARED).bind(t).execute(&mut *tx).await?;
        }
        if !rows.is_empty() {
            let col = |f: fn(&UsageDelta) -> &str| rows.iter().map(|r| f(r).to_string()).collect::<Vec<String>>();
            // Summed first: a statement cannot add to one row twice.
            sqlx::query(
                "INSERT INTO mh_usage (tenant, principal, bucket, metric, name, detail, value) \
                 SELECT t, p, b, m, n, d, sum(v)::bigint FROM unnest($1::text[], $2::text[], $3::timestamptz[], $4::text[], $5::text[], $6::text[], $7::bigint[]) AS u(t, p, b, m, n, d, v) \
                 GROUP BY 1, 2, 3, 4, 5, 6 \
                 ON CONFLICT (tenant, principal, bucket, metric, name, detail) DO UPDATE SET value = mh_usage.value + excluded.value",
            )
            .bind(col(|r| &r.tenant))
            .bind(col(|r| &r.principal))
            .bind(rows.iter().map(|r| r.bucket).collect::<Vec<_>>())
            .bind(col(|r| &r.metric))
            .bind(col(|r| &r.name))
            .bind(col(|r| &r.detail))
            .bind(rows.iter().map(|r| r.value).collect::<Vec<_>>())
            .execute(&mut *tx)
            .await?;
        }
        for s in storage {
            sqlx::query(
                "INSERT INTO mh_usage_storage (tenant, bucket, records, bytes, sampled_at) VALUES ($1, $2, $3, $4, $5) \
                 ON CONFLICT (tenant, bucket) DO UPDATE SET records = excluded.records, bytes = excluded.bytes, sampled_at = excluded.sampled_at \
                 WHERE mh_usage_storage.sampled_at <= excluded.sampled_at",
            )
            .bind(&s.tenant)
            .bind(s.bucket)
            .bind(s.records)
            .bind(s.bytes)
            .bind(s.sampled_at)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn usage_read(&self, tenant: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> anyhow::Result<Vec<UsageDelta>> {
        let rows = sqlx::query(
            "SELECT tenant, principal, bucket, metric, name, detail, value FROM mh_usage WHERE tenant = $1 AND bucket >= $2 AND bucket < $3 ORDER BY principal, bucket, metric, name, detail",
        )
        .bind(tenant)
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(UsageDelta {
                    tenant: r.try_get("tenant")?,
                    principal: r.try_get("principal")?,
                    bucket: r.try_get("bucket")?,
                    metric: r.try_get("metric")?,
                    name: r.try_get("name")?,
                    detail: r.try_get("detail")?,
                    value: r.try_get("value")?,
                })
            })
            .collect()
    }

    pub(crate) async fn usage_sum_read(&self, tenant: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> anyhow::Result<Vec<UsageDelta>> {
        let rows: Vec<(String, String, String, String, i64)> = sqlx::query_as(
            "SELECT principal, metric, name, detail, sum(value)::bigint FROM mh_usage WHERE tenant = $1 AND bucket >= $2 AND bucket < $3 GROUP BY 1, 2, 3, 4 ORDER BY 1, 2, 3, 4",
        )
        .bind(tenant)
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(principal, metric, name, detail, value)| UsageDelta { tenant: tenant.into(), principal, bucket: from, metric, name, detail, value }).collect())
    }

    pub(crate) async fn usage_storage_read(&self, tenant: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> anyhow::Result<Vec<StorageSample>> {
        let rows = sqlx::query("SELECT tenant, bucket, records, bytes, sampled_at FROM mh_usage_storage WHERE tenant = $1 AND bucket >= $2 AND bucket < $3 ORDER BY bucket")
            .bind(tenant)
            .bind(from)
            .bind(to)
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|r| {
                Ok(StorageSample {
                    tenant: r.try_get("tenant")?,
                    bucket: r.try_get("bucket")?,
                    records: r.try_get("records")?,
                    bytes: r.try_get("bytes")?,
                    sampled_at: r.try_get("sampled_at")?,
                })
            })
            .collect()
    }

    pub(crate) async fn usage_first(&self, tenant: &str) -> anyhow::Result<Option<DateTime<Utc>>> {
        Ok(sqlx::query_scalar("SELECT min(bucket) FROM mh_usage WHERE tenant = $1").bind(tenant).fetch_one(&self.pool).await?)
    }

    pub(crate) async fn storage_of(&self, tenant: &str) -> anyhow::Result<(i64, i64)> {
        Ok(sqlx::query_as("SELECT count(*), coalesce(sum(octet_length(content)), 0)::bigint FROM mh_memory WHERE tenant = $1").bind(tenant).fetch_one(&self.pool).await?)
    }

    pub(crate) async fn budget_one(&self, tenant: &str) -> anyhow::Result<Option<TenantBudget>> {
        sqlx::query("SELECT * FROM mh_tenant_budget WHERE tenant = $1").bind(tenant).fetch_optional(&self.pool).await?.as_ref().map(budget_of).transpose()
    }

    pub(crate) async fn budget_all(&self) -> anyhow::Result<Vec<TenantBudget>> {
        sqlx::query("SELECT * FROM mh_tenant_budget ORDER BY tenant").fetch_all(&self.pool).await?.iter().map(budget_of).collect()
    }

    pub(crate) async fn budget_change(&self, change: &BudgetChange) -> anyhow::Result<TenantBudget> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(crate::governance::TENANT_ERASE_SHARED).bind(&change.tenant).execute(&mut *tx).await?;
        sqlx::query(BUDGET_LOCK).bind(&change.tenant).execute(&mut *tx).await?;
        // Read under the lock: the audit event's "before" is what this change replaces.
        let old = sqlx::query("SELECT * FROM mh_tenant_budget WHERE tenant = $1").bind(&change.tenant).fetch_optional(&mut *tx).await?.as_ref().map(budget_of).transpose()?;
        let (new, audit) = change.apply(old.as_ref());
        sqlx::query(
            "INSERT INTO mh_tenant_budget (tenant, spend_mode, spend_cap_micro_usd, records_mode, records_cap, bytes_mode, bytes_cap, updated_at, updated_by, reason) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (tenant) DO UPDATE SET spend_mode = excluded.spend_mode, spend_cap_micro_usd = excluded.spend_cap_micro_usd, records_mode = excluded.records_mode, \
               records_cap = excluded.records_cap, bytes_mode = excluded.bytes_mode, bytes_cap = excluded.bytes_cap, updated_at = excluded.updated_at, \
               updated_by = excluded.updated_by, reason = excluded.reason",
        )
        .bind(&new.tenant)
        .bind(new.spend.mode())
        .bind(cap_of(new.spend)?)
        .bind(new.records.mode())
        .bind(cap_of(new.records)?)
        .bind(new.bytes.mode())
        .bind(cap_of(new.bytes)?)
        .bind(new.updated_at)
        .bind(&new.updated_by)
        .bind(&new.reason)
        .execute(&mut *tx)
        .await?;
        // A threshold crossed again under the new budget is marked and audited again.
        sqlx::query("UPDATE mh_budget_period SET soft_at = NULL, deferred_at = NULL, lowered_at = NULL, capped_at = NULL, quota_at = NULL WHERE tenant = $1 AND period_start = $2")
            .bind(&change.tenant)
            .bind(change.period_start)
            .execute(&mut *tx)
            .await?;
        // The jobs the old limits put back are due now, under the new ones: with the change or
        // not at all.
        sqlx::query("UPDATE mh_enrich_job SET run_after = now() WHERE tenant = $1 AND status = 'pending' AND deferred_reason IS NOT NULL AND run_after > now()")
            .bind(&change.tenant)
            .execute(&mut *tx)
            .await?;
        self.audit_in(&mut tx, &change.tenant, &audit).await?;
        tx.commit().await?;
        Ok(new)
    }

    pub(crate) async fn budget_period_one(&self, tenant: &str, start: DateTime<Utc>) -> anyhow::Result<Option<BudgetPeriod>> {
        sqlx::query(period_with_reserved!("WHERE p.tenant = $1 AND p.period_start = $2"))
            .bind(tenant)
            .bind(start)
            .fetch_optional(&self.pool)
            .await?
            .as_ref()
            .map(period_with_reserved)
            .transpose()
    }

    pub(crate) async fn budget_period_all(&self, start: DateTime<Utc>) -> anyhow::Result<Vec<BudgetPeriod>> {
        sqlx::query(period_with_reserved!("WHERE p.period_start = $1 ORDER BY p.tenant")).bind(start).fetch_all(&self.pool).await?.iter().map(period_with_reserved).collect()
    }

    pub(crate) async fn budget_reserved_sum(&self, tenant: &str, start: DateTime<Utc>) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar("SELECT coalesce(sum(amount_micro_usd), 0)::bigint FROM mh_budget_reservation WHERE tenant = $1 AND period_start = $2 AND lapsed_at IS NULL")
            .bind(tenant)
            .bind(start)
            .fetch_one(&self.pool)
            .await?)
    }

    pub(crate) async fn budget_take(&self, req: &ReserveRequest) -> anyhow::Result<ReserveOutcome> {
        anyhow::ensure!(req.amount_micro_usd >= 0, "a reservation is not negative");
        let mut tx = self.pool.begin().await?;
        sqlx::query(crate::governance::TENANT_ERASE_SHARED).bind(&req.tenant).execute(&mut *tx).await?;
        // An erasure since the work began: a reservation would bring the tenant's rows back.
        // Read after the lock, so an erasure this waited for is seen.
        let erased: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM mh_deletion_ledger WHERE tenant = $1 AND scope = 'tenant' AND at >= $2)")
            .bind(&req.tenant)
            .bind(req.began)
            .fetch_one(&mut *tx)
            .await?;
        anyhow::ensure!(!erased, "the tenant was erased after this work began");
        // The row lock is what makes the decision and the reservation one step: a second
        // caller waits here and then reads the first one's reservation.
        let period = Self::period_locked(&mut tx, &req.tenant, req.period_start, req.period_end).await?;
        let budget = sqlx::query("SELECT * FROM mh_tenant_budget WHERE tenant = $1").bind(&req.tenant).fetch_optional(&mut *tx).await?.as_ref().map(budget_of).transpose()?;
        let reserved: i64 =
            sqlx::query_scalar("SELECT coalesce(sum(amount_micro_usd), 0)::bigint FROM mh_budget_reservation WHERE tenant = $1 AND period_start = $2 AND lapsed_at IS NULL")
                .bind(&req.tenant)
                .bind(req.period_start)
                .fetch_one(&mut *tx)
                .await?;
        let d = decide(req, budget.as_ref(), &period, reserved);
        let held = d.granted && req.hold;
        if held {
            sqlx::query("INSERT INTO mh_budget_reservation (id, tenant, period_start, amount_micro_usd, purpose, created_at, expires_at) VALUES ($1, $2, $3, $4, $5, $6, $7)")
                .bind(req.id)
                .bind(&req.tenant)
                .bind(req.period_start)
                .bind(req.amount_micro_usd)
                .bind(&req.purpose)
                .bind(req.now)
                .bind(req.expires_at)
                .execute(&mut *tx)
                .await?;
        } else if !d.granted && req.hold {
            sqlx::query("UPDATE mh_budget_period SET refused_calls = refused_calls + 1 WHERE tenant = $1 AND period_start = $2")
                .bind(&req.tenant)
                .bind(req.period_start)
                .execute(&mut *tx)
                .await?;
        }
        let mut marked = vec![];
        for (mark, audit) in &d.marks {
            if Self::set_mark(&mut tx, &req.tenant, req.period_start, *mark, req.now).await? {
                self.audit_in(&mut tx, &req.tenant, audit).await?;
                marked.push(*mark);
            }
        }
        tx.commit().await?;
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

    pub(crate) async fn budget_end(&self, id: Uuid, how: Settlement) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        let Some((tenant, start, amount, lapsed)): Option<(String, DateTime<Utc>, i64, bool)> =
            sqlx::query_as("DELETE FROM mh_budget_reservation WHERE id = $1 RETURNING tenant, period_start, amount_micro_usd, lapsed_at IS NOT NULL")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
        else {
            return Ok(false);
        };
        // It had lapsed and was charged in full: that charge is taken back for the real one.
        let undone = if lapsed { amount } else { 0 };
        // The period it was reserved in, also when that period has ended since.
        let (micro, calls, unpriced, failed) = match how {
            Settlement::Spent { micro_usd, priced } => (micro_usd.max(0), 1i64, (!priced) as i64, 0i64),
            Settlement::Failed => (0, 0, 0, 1),
            Settlement::Unsent => (0, 0, 0, 0),
        };
        let n = sqlx::query(
            "UPDATE mh_budget_period SET spent_micro_usd = spent_micro_usd - $7 + $3, expired_micro_usd = expired_micro_usd - $7, calls = calls + $4, \
             unpriced_calls = unpriced_calls + $5, failed_calls = failed_calls + $6 \
             WHERE tenant = $1 AND period_start = $2",
        )
        .bind(&tenant)
        .bind(start)
        .bind(micro)
        .bind(calls)
        .bind(unpriced)
        .bind(failed)
        .bind(undone)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        anyhow::ensure!(n == 1, "a reservation's period row is missing: the spend was not counted");
        if lapsed {
            self.audit_in(&mut tx, &tenant, &late_audit(start, amount, micro)).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(crate) async fn budget_lapse(&self, now: DateTime<Utc>) -> anyhow::Result<u64> {
        let mut tx = self.pool.begin().await?;
        let gone: Vec<(String, DateTime<Utc>, i64, i64)> = sqlx::query_as(
            // One that is being settled at this moment is left to its settlement.
            "WITH due AS (SELECT id FROM mh_budget_reservation WHERE expires_at <= $1 AND lapsed_at IS NULL ORDER BY id FOR UPDATE SKIP LOCKED), \
             gone AS (UPDATE mh_budget_reservation r SET lapsed_at = $1 FROM due WHERE r.id = due.id RETURNING r.tenant, r.period_start, r.amount_micro_usd) \
             SELECT tenant, period_start, count(*), sum(amount_micro_usd)::bigint FROM gone GROUP BY 1, 2 ORDER BY 1, 2",
        )
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        let mut total = 0u64;
        let mut events = vec![];
        for (tenant, start, n, micro) in gone {
            // Charged in full: the call may have been made, and the budget is never under
            // what was spent.
            let rows = sqlx::query(
                "UPDATE mh_budget_period SET spent_micro_usd = spent_micro_usd + $3, expired_micro_usd = expired_micro_usd + $3 WHERE tenant = $1 AND period_start = $2",
            )
            .bind(&tenant)
            .bind(start)
            .bind(micro)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            anyhow::ensure!(rows == 1, "a lapsed reservation's period row is missing: nothing was changed");
            events.push((tenant, expired_audit(start, n as u64, micro)));
            total += n as u64;
        }
        sqlx::query("DELETE FROM mh_budget_reservation WHERE id IN (SELECT id FROM mh_budget_reservation WHERE lapsed_at <= $1 FOR UPDATE SKIP LOCKED)")
            .bind(now - memhouse_core::economics::LAPSED_KEPT)
            .execute(&mut *tx)
            .await?;
        // After every period row: an audit event takes the log's lock until the commit, and a
        // reservation takes its period first and that lock second.
        for (tenant, audit) in &events {
            self.audit_in(&mut tx, tenant, audit).await?;
        }
        tx.commit().await?;
        Ok(total)
    }

    pub(crate) async fn budget_mark_once(&self, tenant: &str, start: DateTime<Utc>, end: DateTime<Utc>, mark: Mark, audit: &AuditEntry) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(crate::governance::TENANT_ERASE_SHARED).bind(tenant).execute(&mut *tx).await?;
        Self::period_locked(&mut tx, tenant, start, end).await?;
        let set = Self::set_mark(&mut tx, tenant, start, mark, Utc::now()).await?;
        if set {
            self.audit_in(&mut tx, tenant, audit).await?;
        }
        tx.commit().await?;
        Ok(set)
    }

    pub(crate) async fn enrich_put_back(&self, id: i64, attempt: i32, until: DateTime<Utc>, reason: &str, budget_at: Option<DateTime<Utc>>) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        let Some(tenant): Option<String> = sqlx::query_scalar("SELECT tenant FROM mh_enrich_job WHERE id = $1").bind(id).fetch_optional(&mut *tx).await? else { return Ok(()) };
        // The lock a budget change holds: this is wholly before one, which then makes the job
        // due, or wholly after it, and reads what it wrote.
        sqlx::query(BUDGET_LOCK).bind(&tenant).execute(&mut *tx).await?;
        sqlx::query(
            "UPDATE mh_enrich_job SET status = 'pending', locked_until = NULL, attempts = greatest(attempts - 1, 0), deferred_reason = $3, \
               run_after = CASE WHEN (SELECT updated_at FROM mh_tenant_budget WHERE tenant = $4) IS DISTINCT FROM $5 THEN now() ELSE $2 END \
             WHERE id = $1 AND status = 'running' AND attempts = $6",
        )
        .bind(id)
        .bind(until)
        .bind(reason)
        .bind(&tenant)
        .bind(budget_at)
        .bind(attempt)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

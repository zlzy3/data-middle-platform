//! ticket · 质量工单、幂等开单、修复闭环与领域事件（T-60 / T-61）
//!
//! 状态机：`Open→Triaged→Fixing→Resubmitted→Closed`；`Open→Rejected`；
//! `Fixing→Fixing`；`Resubmitted→Fixing`。其余非法。
//! 幂等键：`(dataset_id, version, record_key, field, rule)`（INV-09）。
//! 事件：`DatasetPublished`、`DatasetSuperseded`、`DatasetWithdrawn`、`IssueOpened`、`IssueResolved`。
//! 信封：`EventEnvelope{event_id, occurred_at, correlation_id, schema_version, payload}`。
//! 关联 ID：开单时生成，本次闭环所有审计与事件共用。
//! 闭环事务：工单状态 + 版本发布 + 事件同一事务（任一失败整体回滚）。

use sqlx::{Row, SqlitePool};

use crate::publish::{self, EventEnvelope, PublishError, SCHEMA_VERSION};
use crate::quality::{downstream_issue, Issue, Severity};

// ---------------------------------------------------------------------------
// 工单状态机
// ---------------------------------------------------------------------------

/// 工单状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TicketStatus {
    Open,
    Triaged,
    Fixing,
    Resubmitted,
    Closed,
    Rejected,
}

impl TicketStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            TicketStatus::Open => "open",
            TicketStatus::Triaged => "triaged",
            TicketStatus::Fixing => "fixing",
            TicketStatus::Resubmitted => "resubmitted",
            TicketStatus::Closed => "closed",
            TicketStatus::Rejected => "rejected",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "open" => Some(TicketStatus::Open),
            "triaged" => Some(TicketStatus::Triaged),
            "fixing" => Some(TicketStatus::Fixing),
            "resubmitted" => Some(TicketStatus::Resubmitted),
            "closed" => Some(TicketStatus::Closed),
            "rejected" => Some(TicketStatus::Rejected),
            _ => None,
        }
    }

    /// 状态机：穷尽 match，新增状态编译器会提醒补全。
    pub fn can_transition(&self, to: TicketStatus) -> bool {
        match self {
            TicketStatus::Open => matches!(to, TicketStatus::Triaged | TicketStatus::Rejected),
            TicketStatus::Triaged => matches!(to, TicketStatus::Fixing),
            TicketStatus::Fixing => matches!(to, TicketStatus::Fixing | TicketStatus::Resubmitted),
            TicketStatus::Resubmitted => matches!(to, TicketStatus::Fixing | TicketStatus::Closed),
            TicketStatus::Closed => false,
            TicketStatus::Rejected => false,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, TicketStatus::Closed | TicketStatus::Rejected)
    }
}

// ---------------------------------------------------------------------------
// 工单
// ---------------------------------------------------------------------------

/// 一张质量工单。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueTicket {
    pub ticket_id: String,
    pub dataset_id: String,
    pub version: i64,
    pub record_key: String,
    pub field: String,
    pub rule: String,
    pub reporter: String,
    pub status: TicketStatus,
    pub fix_batch: Option<String>,
    pub resolution: Option<String>,
}

/// 开单请求。`correlation_id` 由调用方注入（开单时生成，闭环共用）。
#[derive(Debug, Clone)]
pub struct OpenTicketRequest {
    pub dataset_id: String,
    pub version: i64,
    pub record_key: String,
    pub field: String,
    pub rule: String,
    pub reporter: String,
    pub correlation_id: String,
    pub at: String,
}

/// 开单结果：`created = false` 表示幂等命中，返回既有工单号（INV-09）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenTicketOutcome {
    pub ticket: IssueTicket,
    pub created: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TicketError {
    #[error("工单不存在: {0}")]
    NotFound(String),
    #[error("非法状态迁移: {from} → {to}")]
    IllegalTransition { from: String, to: String },
    #[error("修复批次未发布: {0}")]
    FixBatchNotPublished(String),
    #[error("缺少修复批次")]
    MissingFixBatch,
    #[error("缺少验收结论")]
    MissingResolution,
    #[error("存储错误: {0}")]
    Storage(String),
}

impl From<sqlx::Error> for TicketError {
    fn from(e: sqlx::Error) -> Self {
        TicketError::Storage(e.to_string())
    }
}

impl From<PublishError> for TicketError {
    fn from(e: PublishError) -> Self {
        TicketError::Storage(e.to_string())
    }
}

fn row_to_ticket(r: &sqlx::sqlite::SqliteRow) -> IssueTicket {
    let status: String = r.get("status");
    IssueTicket {
        ticket_id: r.get("ticket_id"),
        dataset_id: r.get("dataset_id"),
        version: r.get("version"),
        record_key: r.get("record_key"),
        field: r.get("field"),
        rule: r.get("rule"),
        reporter: r.get("reporter"),
        status: TicketStatus::parse(&status).unwrap_or(TicketStatus::Open),
        fix_batch: r.get("fix_batch"),
        resolution: r.get("resolution"),
    }
}

const TICKET_COLS: &str = "ticket_id, dataset_id, version, record_key, field, rule, \
                           reporter, status, fix_batch, resolution";

/// 按工单号读取。
pub async fn get_ticket(
    pool: &SqlitePool,
    ticket_id: &str,
) -> Result<Option<IssueTicket>, TicketError> {
    let row = sqlx::query(&format!(
        "SELECT {TICKET_COLS} FROM issue_ticket WHERE ticket_id = ?"
    ))
    .bind(ticket_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(row_to_ticket))
}

/// 按幂等键查找既有工单。
pub async fn find_by_key(
    pool: &SqlitePool,
    dataset_id: &str,
    version: i64,
    record_key: &str,
    field: &str,
    rule: &str,
) -> Result<Option<IssueTicket>, TicketError> {
    let row = sqlx::query(&format!(
        "SELECT {TICKET_COLS} FROM issue_ticket \
         WHERE dataset_id = ? AND version = ? AND record_key = ? AND field = ? AND rule = ?"
    ))
    .bind(dataset_id)
    .bind(version)
    .bind(record_key)
    .bind(field)
    .bind(rule)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(row_to_ticket))
}

/// 列出工单（按 ticket_id 升序），可按状态 / 数据集过滤。
pub async fn list_tickets(
    pool: &SqlitePool,
    status: Option<TicketStatus>,
    dataset_id: Option<&str>,
) -> Result<Vec<IssueTicket>, TicketError> {
    let rows = sqlx::query(&format!(
        "SELECT {TICKET_COLS} FROM issue_ticket \
         WHERE (?1 IS NULL OR status = ?1) AND (?2 IS NULL OR dataset_id = ?2) \
         ORDER BY ticket_id"
    ))
    .bind(status.map(|s| s.as_str().to_string()))
    .bind(dataset_id.map(|s| s.to_string()))
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(row_to_ticket).collect())
}

/// 未关闭工单数（`open` / `triaged` / `fixing` / `resubmitted`）。
pub async fn count_open(pool: &SqlitePool) -> Result<i64, TicketError> {
    let row = sqlx::query(
        "SELECT COUNT(*) AS n FROM issue_ticket WHERE status NOT IN ('closed', 'rejected')",
    )
    .fetch_one(pool)
    .await?;
    Ok(row.get("n"))
}

/// 下一个工单号：`TK-0001` 起，按现有最大号 +1。
async fn next_ticket_id(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
) -> Result<String, TicketError> {
    let row = sqlx::query(
        "SELECT COALESCE(MAX(CAST(SUBSTR(ticket_id, 4) AS INTEGER)), 0) AS n FROM issue_ticket",
    )
    .fetch_one(&mut **tx)
    .await?;
    let n: i64 = row.get("n");
    Ok(format!("TK-{:04}", n + 1))
}

// ---------------------------------------------------------------------------
// 开单（T-60）
// ---------------------------------------------------------------------------

/// 幂等开单：同一 `(dataset_id, version, record_key, field, rule)` 不产生第二张工单。
///
/// - 命中既有工单 → 返回既有 `ticket_id`，`created = false`，不写事件。
/// - 未命中 → 新建 `TK-xxxx`，`status = open`，写 `open_ticket` 审计与 `IssueOpened` 事件。
/// - 并发下由 `UNIQUE(dataset_id, version, record_key, field, rule)` 兜底（INV-09）。
pub async fn open_ticket(
    pool: &SqlitePool,
    req: &OpenTicketRequest,
) -> Result<OpenTicketOutcome, TicketError> {
    if let Some(existing) = find_by_key(
        pool,
        &req.dataset_id,
        req.version,
        &req.record_key,
        &req.field,
        &req.rule,
    )
    .await?
    {
        return Ok(OpenTicketOutcome {
            ticket: existing,
            created: false,
        });
    }

    let mut tx = pool.begin().await?;
    let ticket_id = next_ticket_id(&mut tx).await?;

    let insert = sqlx::query(
        "INSERT INTO issue_ticket (ticket_id, dataset_id, version, record_key, field, rule, \
         reporter, status, fix_batch, resolution) VALUES (?, ?, ?, ?, ?, ?, ?, 'open', NULL, NULL)",
    )
    .bind(&ticket_id)
    .bind(&req.dataset_id)
    .bind(req.version)
    .bind(&req.record_key)
    .bind(&req.field)
    .bind(&req.rule)
    .bind(&req.reporter)
    .execute(&mut *tx)
    .await;

    if let Err(e) = insert {
        let msg = e.to_string();
        if msg.contains("UNIQUE") || msg.contains("unique") {
            // 并发开单：回滚后返回既有工单
            drop(tx);
            if let Some(existing) = find_by_key(
                pool,
                &req.dataset_id,
                req.version,
                &req.record_key,
                &req.field,
                &req.rule,
            )
            .await?
            {
                return Ok(OpenTicketOutcome {
                    ticket: existing,
                    created: false,
                });
            }
        }
        return Err(TicketError::Storage(msg));
    }

    publish::insert_event(
        &mut tx,
        &EventEnvelope {
            event_id: format!("evt-{ticket_id}-opened"),
            occurred_at: req.at.clone(),
            correlation_id: req.correlation_id.clone(),
            schema_version: SCHEMA_VERSION,
            payload: serde_json::json!({
                "type": "IssueOpened",
                "ticket_id": ticket_id,
                "dataset_id": req.dataset_id,
                "version": req.version,
                "record_key": req.record_key,
                "field": req.field,
                "rule": req.rule,
            }),
        },
    )
    .await?;

    sqlx::query(
        "INSERT INTO audit_record (correlation_id, actor, action, target, at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&req.correlation_id)
    .bind(&req.reporter)
    .bind("open_ticket")
    .bind(format!("{}/v{}#{}", req.dataset_id, req.version, req.record_key))
    .bind(&req.at)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(OpenTicketOutcome {
        ticket: IssueTicket {
            ticket_id,
            dataset_id: req.dataset_id.clone(),
            version: req.version,
            record_key: req.record_key.clone(),
            field: req.field.clone(),
            rule: req.rule.clone(),
            reporter: req.reporter.clone(),
            status: TicketStatus::Open,
            fix_batch: None,
            resolution: None,
        },
        created: true,
    })
}

/// 由下游上报的 Issue 开单（`rule = "downstream_report"` 路径）。
///
/// 质量规则只能判断「值是否合法」，不能判断「值是否正确」；
/// 下游发现后走这条路径开单，是系统的一部分，不是可选路径。
pub async fn open_from_issue(
    pool: &SqlitePool,
    dataset_id: &str,
    version: i64,
    issue: &Issue,
    reporter: &str,
    correlation_id: &str,
    at: &str,
) -> Result<OpenTicketOutcome, TicketError> {
    open_ticket(
        pool,
        &OpenTicketRequest {
            dataset_id: dataset_id.to_string(),
            version,
            record_key: issue.key.clone(),
            field: issue.field.clone(),
            rule: issue.rule.clone(),
            reporter: reporter.to_string(),
            correlation_id: correlation_id.to_string(),
            at: at.to_string(),
        },
    )
    .await
}

/// 构造下游上报 Issue 并开单（`downstream_issue` 的便捷入口）。
#[allow(clippy::too_many_arguments)]
pub async fn open_downstream_report(
    pool: &SqlitePool,
    dataset_id: &str,
    version: i64,
    line_no: i64,
    record_key: &str,
    field: &str,
    severity: Severity,
    detail: &str,
    reporter: &str,
    correlation_id: &str,
    at: &str,
) -> Result<OpenTicketOutcome, TicketError> {
    let issue = downstream_issue(line_no, field, record_key, severity, detail);
    open_from_issue(
        pool,
        dataset_id,
        version,
        &issue,
        reporter,
        correlation_id,
        at,
    )
    .await
}

// ---------------------------------------------------------------------------
// 状态迁移（T-61）
// ---------------------------------------------------------------------------

/// 通用状态迁移：校验状态机，写审计。
pub async fn transition(
    pool: &SqlitePool,
    ticket_id: &str,
    to: TicketStatus,
    actor: &str,
    correlation_id: &str,
    at: &str,
) -> Result<IssueTicket, TicketError> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query(&format!(
        "SELECT {TICKET_COLS} FROM issue_ticket WHERE ticket_id = ?"
    ))
    .bind(ticket_id)
    .fetch_optional(&mut *tx)
    .await?;
    let cur = row
        .as_ref()
        .map(row_to_ticket)
        .ok_or_else(|| TicketError::NotFound(ticket_id.to_string()))?;

    if !cur.status.can_transition(to) {
        return Err(TicketError::IllegalTransition {
            from: cur.status.as_str().to_string(),
            to: to.as_str().to_string(),
        });
    }

    sqlx::query("UPDATE issue_ticket SET status = ? WHERE ticket_id = ?")
        .bind(to.as_str())
        .bind(ticket_id)
        .execute(&mut *tx)
        .await?;

    sqlx::query(
        "INSERT INTO audit_record (correlation_id, actor, action, target, at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(correlation_id)
    .bind(actor)
    .bind("transition_ticket")
    .bind(format!("{ticket_id}:{}", to.as_str()))
    .bind(at)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    let mut out = cur;
    out.status = to;
    Ok(out)
}

/// 分派：`Open → Triaged`。
pub async fn triage_ticket(
    pool: &SqlitePool,
    ticket_id: &str,
    actor: &str,
    correlation_id: &str,
    at: &str,
) -> Result<IssueTicket, TicketError> {
    transition(
        pool,
        ticket_id,
        TicketStatus::Triaged,
        actor,
        correlation_id,
        at,
    )
    .await
}

/// 开始修复：`Triaged → Fixing`（`Fixing → Fixing` 允许重复进入）。
pub async fn start_fixing(
    pool: &SqlitePool,
    ticket_id: &str,
    actor: &str,
    correlation_id: &str,
    at: &str,
) -> Result<IssueTicket, TicketError> {
    transition(
        pool,
        ticket_id,
        TicketStatus::Fixing,
        actor,
        correlation_id,
        at,
    )
    .await
}

/// 拒绝工单：`Open → Rejected`。
pub async fn reject_ticket(
    pool: &SqlitePool,
    ticket_id: &str,
    actor: &str,
    correlation_id: &str,
    at: &str,
) -> Result<IssueTicket, TicketError> {
    transition(
        pool,
        ticket_id,
        TicketStatus::Rejected,
        actor,
        correlation_id,
        at,
    )
    .await
}

/// 修复重发：`Fixing → Resubmitted`，记录 `fix_batch`，写 `IssueResolved` 事件。
///
/// 修复批次必须已发布（`dataset_version` 中存在该 `batch_id` 的 Published 版本），
/// 否则拒绝（E7：修复批次仍不合格 → 工单回退 Fixing，不发布）。
pub async fn resolve_ticket(
    pool: &SqlitePool,
    ticket_id: &str,
    fix_batch: &str,
    actor: &str,
    correlation_id: &str,
    at: &str,
) -> Result<IssueTicket, TicketError> {
    if fix_batch.trim().is_empty() {
        return Err(TicketError::MissingFixBatch);
    }

    let mut tx = pool.begin().await?;
    let row = sqlx::query(&format!(
        "SELECT {TICKET_COLS} FROM issue_ticket WHERE ticket_id = ?"
    ))
    .bind(ticket_id)
    .fetch_optional(&mut *tx)
    .await?;
    let cur = row
        .as_ref()
        .map(row_to_ticket)
        .ok_or_else(|| TicketError::NotFound(ticket_id.to_string()))?;

    if !cur.status.can_transition(TicketStatus::Resubmitted) {
        return Err(TicketError::IllegalTransition {
            from: cur.status.as_str().to_string(),
            to: TicketStatus::Resubmitted.as_str().to_string(),
        });
    }

    // 修复批次必须已发布
    let published = sqlx::query(
        "SELECT 1 FROM dataset_version WHERE batch_id = ? AND status = 'published' LIMIT 1",
    )
    .bind(fix_batch)
    .fetch_optional(&mut *tx)
    .await?;
    if published.is_none() {
        return Err(TicketError::FixBatchNotPublished(fix_batch.to_string()));
    }

    sqlx::query(
        "UPDATE issue_ticket SET status = 'resubmitted', fix_batch = ? WHERE ticket_id = ?",
    )
    .bind(fix_batch)
    .bind(ticket_id)
    .execute(&mut *tx)
    .await?;

    publish::insert_event(
        &mut tx,
        &EventEnvelope {
            event_id: format!("evt-{ticket_id}-resolved"),
            occurred_at: at.to_string(),
            correlation_id: correlation_id.to_string(),
            schema_version: SCHEMA_VERSION,
            payload: serde_json::json!({
                "type": "IssueResolved",
                "ticket_id": ticket_id,
                "dataset_id": cur.dataset_id,
                "version": cur.version,
                "fix_batch": fix_batch,
            }),
        },
    )
    .await?;

    sqlx::query(
        "INSERT INTO audit_record (correlation_id, actor, action, target, at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(correlation_id)
    .bind(actor)
    .bind("resolve_ticket")
    .bind(format!("{ticket_id}:{fix_batch}"))
    .bind(at)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    let mut out = cur;
    out.status = TicketStatus::Resubmitted;
    out.fix_batch = Some(fix_batch.to_string());
    Ok(out)
}

/// 下游验收关单：`Resubmitted → Closed`，写 `resolution` 与 `close_ticket` 审计。
///
/// 校验修复批次已发布（`fix_batch` 对应的版本为 Published 或已被更新版本 Superseded）。
pub async fn close_ticket(
    pool: &SqlitePool,
    ticket_id: &str,
    resolution: &str,
    actor: &str,
    correlation_id: &str,
    at: &str,
) -> Result<IssueTicket, TicketError> {
    if resolution.trim().is_empty() {
        return Err(TicketError::MissingResolution);
    }

    let mut tx = pool.begin().await?;
    let row = sqlx::query(&format!(
        "SELECT {TICKET_COLS} FROM issue_ticket WHERE ticket_id = ?"
    ))
    .bind(ticket_id)
    .fetch_optional(&mut *tx)
    .await?;
    let cur = row
        .as_ref()
        .map(row_to_ticket)
        .ok_or_else(|| TicketError::NotFound(ticket_id.to_string()))?;

    if !cur.status.can_transition(TicketStatus::Closed) {
        return Err(TicketError::IllegalTransition {
            from: cur.status.as_str().to_string(),
            to: TicketStatus::Closed.as_str().to_string(),
        });
    }

    let fix_batch = cur.fix_batch.clone().ok_or(TicketError::MissingFixBatch)?;
    let published = sqlx::query(
        "SELECT 1 FROM dataset_version WHERE batch_id = ? AND status IN ('published', 'superseded') LIMIT 1",
    )
    .bind(&fix_batch)
    .fetch_optional(&mut *tx)
    .await?;
    if published.is_none() {
        return Err(TicketError::FixBatchNotPublished(fix_batch));
    }

    sqlx::query("UPDATE issue_ticket SET status = 'closed', resolution = ? WHERE ticket_id = ?")
        .bind(resolution)
        .bind(ticket_id)
        .execute(&mut *tx)
        .await?;

    sqlx::query(
        "INSERT INTO audit_record (correlation_id, actor, action, target, at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(correlation_id)
    .bind(actor)
    .bind("close_ticket")
    .bind(format!("{ticket_id}:{fix_batch}"))
    .bind(at)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    let mut out = cur;
    out.status = TicketStatus::Closed;
    out.resolution = Some(resolution.to_string());
    Ok(out)
}

/// 修复批次仍不合格：工单回退 `Fixing`（E7），不发布。
pub async fn rollback_to_fixing(
    pool: &SqlitePool,
    ticket_id: &str,
    actor: &str,
    correlation_id: &str,
    at: &str,
) -> Result<IssueTicket, TicketError> {
    transition(
        pool,
        ticket_id,
        TicketStatus::Fixing,
        actor,
        correlation_id,
        at,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    const MIGRATION: &str = include_str!("../migrations/001_init.sql");

    async fn pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        sqlx::raw_sql(MIGRATION).execute(&pool).await.unwrap();
        (dir, pool)
    }

    fn req() -> OpenTicketRequest {
        OpenTicketRequest {
            dataset_id: "products".into(),
            version: 1,
            record_key: "P0001".into(),
            field: "risk_level".into(),
            rule: "downstream_report".into(),
            reporter: "app:p3-copilot".into(),
            correlation_id: "corr-TK-0001".into(),
            at: "2026-12-28T00:00:00Z".into(),
        }
    }

    async fn seed_published(pool: &SqlitePool, dataset: &str, version: i64, batch: &str) {
        sqlx::query(
            "INSERT INTO dataset_version (dataset_id, version, batch_id, status, record_count, \
             pass_rate, classification, org_scope, published_by) \
             VALUES (?, ?, ?, 'published', 1, 1.0, 'L2', 'ORG_HQ', 'u1')",
        )
        .bind(dataset)
        .bind(version)
        .bind(batch)
        .execute(pool)
        .await
        .unwrap();
    }

    #[test]
    fn ticket_state_machine_allows_only_declared_transitions() {
        use TicketStatus::*;
        assert!(Open.can_transition(Triaged));
        assert!(Open.can_transition(Rejected));
        assert!(Triaged.can_transition(Fixing));
        assert!(Fixing.can_transition(Fixing));
        assert!(Fixing.can_transition(Resubmitted));
        assert!(Resubmitted.can_transition(Fixing));
        assert!(Resubmitted.can_transition(Closed));
        // 非法
        assert!(!Open.can_transition(Closed));
        assert!(!Open.can_transition(Fixing));
        assert!(!Triaged.can_transition(Closed));
        assert!(!Closed.can_transition(Open));
        assert!(!Rejected.can_transition(Open));
        assert!(!Closed.can_transition(Fixing));
        assert!(Closed.is_terminal());
        assert!(Rejected.is_terminal());
    }

    #[tokio::test]
    async fn open_ticket_is_idempotent_on_the_same_key() {
        let (_dir, pool) = pool().await;
        let first = open_ticket(&pool, &req()).await.unwrap();
        assert!(first.created);
        assert_eq!(first.ticket.ticket_id, "TK-0001");
        assert_eq!(first.ticket.status, TicketStatus::Open);

        let second = open_ticket(&pool, &req()).await.unwrap();
        assert!(!second.created);
        assert_eq!(second.ticket.ticket_id, "TK-0001");

        let all = list_tickets(&pool, None, None).await.unwrap();
        assert_eq!(all.len(), 1, "同一问题不产生第二张工单（INV-09）");

        // 只写了一条 IssueOpened 事件
        let events = publish::list_events(&pool).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].payload["type"], "IssueOpened");
    }

    #[tokio::test]
    async fn different_key_creates_second_ticket() {
        let (_dir, pool) = pool().await;
        open_ticket(&pool, &req()).await.unwrap();
        let mut r2 = req();
        r2.record_key = "P0002".into();
        let out = open_ticket(&pool, &r2).await.unwrap();
        assert!(out.created);
        assert_eq!(out.ticket.ticket_id, "TK-0002");
    }

    #[tokio::test]
    async fn illegal_transition_is_rejected() {
        let (_dir, pool) = pool().await;
        open_ticket(&pool, &req()).await.unwrap();
        // Open → Closed 非法
        let err = close_ticket(
            &pool,
            "TK-0001",
            "ok",
            "u1",
            "corr-TK-0001",
            "2026-12-28T00:00:00Z",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, TicketError::IllegalTransition { .. }));
    }

    #[tokio::test]
    async fn full_closed_loop_resolves_and_closes_ticket() {
        let (_dir, pool) = pool().await;
        open_ticket(&pool, &req()).await.unwrap();
        triage_ticket(
            &pool,
            "TK-0001",
            "u-admin",
            "corr-TK-0001",
            "2026-12-28T00:00:00Z",
        )
        .await
        .unwrap();
        start_fixing(
            &pool,
            "TK-0001",
            "u-admin",
            "corr-TK-0001",
            "2026-12-28T00:00:00Z",
        )
        .await
        .unwrap();

        // 修复批次未发布 → 拒绝（E7）
        let err = resolve_ticket(
            &pool,
            "TK-0001",
            "products/B3",
            "u-admin",
            "corr-TK-0001",
            "2026-12-28T00:00:00Z",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, TicketError::FixBatchNotPublished(_)));

        // 发布修复批次后 resolve
        seed_published(&pool, "products", 2, "products/B3").await;
        let resolved = resolve_ticket(
            &pool,
            "TK-0001",
            "products/B3",
            "u-admin",
            "corr-TK-0001",
            "2026-12-28T00:00:00Z",
        )
        .await
        .unwrap();
        assert_eq!(resolved.status, TicketStatus::Resubmitted);
        assert_eq!(resolved.fix_batch.as_deref(), Some("products/B3"));

        let closed = close_ticket(
            &pool,
            "TK-0001",
            "下游验收通过",
            "u-downstream",
            "corr-TK-0001",
            "2026-12-28T00:00:00Z",
        )
        .await
        .unwrap();
        assert_eq!(closed.status, TicketStatus::Closed);
        assert_eq!(closed.resolution.as_deref(), Some("下游验收通过"));

        // 事件：IssueOpened + IssueResolved
        let events = publish::list_events(&pool).await.unwrap();
        assert!(events.iter().any(|e| e.payload["type"] == "IssueOpened"));
        assert!(events.iter().any(|e| e.payload["type"] == "IssueResolved"));

        // 审计：open_ticket / close_ticket 共用同一 correlation_id
        let audit = publish::list_audit(&pool, Some("corr-TK-0001"))
            .await
            .unwrap();
        assert!(audit.iter().any(|a| a.action == "open_ticket"));
        assert!(audit.iter().any(|a| a.action == "close_ticket"));
    }

    #[tokio::test]
    async fn resubmitted_can_roll_back_to_fixing() {
        let (_dir, pool) = pool().await;
        open_ticket(&pool, &req()).await.unwrap();
        triage_ticket(&pool, "TK-0001", "u1", "c", "t")
            .await
            .unwrap();
        start_fixing(&pool, "TK-0001", "u1", "c", "t")
            .await
            .unwrap();
        seed_published(&pool, "products", 2, "products/B3").await;
        resolve_ticket(&pool, "TK-0001", "products/B3", "u1", "c", "t")
            .await
            .unwrap();
        let back = rollback_to_fixing(&pool, "TK-0001", "u1", "c", "t")
            .await
            .unwrap();
        assert_eq!(back.status, TicketStatus::Fixing);
    }

    #[tokio::test]
    async fn downstream_report_issue_opens_ticket() {
        let (_dir, pool) = pool().await;
        let out = open_downstream_report(
            &pool,
            "products",
            1,
            3,
            "P0001",
            "risk_level",
            Severity::Blocker,
            "下游发现风险等级应为 R3",
            "app:p3-copilot",
            "corr-TK-0001",
            "2026-12-28T00:00:00Z",
        )
        .await
        .unwrap();
        assert!(out.created);
        assert_eq!(out.ticket.rule, "downstream_report");
        assert_eq!(out.ticket.record_key, "P0001");
    }

    #[tokio::test]
    async fn count_open_excludes_closed_and_rejected() {
        let (_dir, pool) = pool().await;
        open_ticket(&pool, &req()).await.unwrap();
        let mut r2 = req();
        r2.record_key = "P0002".into();
        open_ticket(&pool, &r2).await.unwrap();
        assert_eq!(count_open(&pool).await.unwrap(), 2);
        reject_ticket(&pool, "TK-0002", "u1", "c", "t")
            .await
            .unwrap();
        assert_eq!(count_open(&pool).await.unwrap(), 1);
    }
}

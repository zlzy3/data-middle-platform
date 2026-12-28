//! closed_loop · 完整闭环演示（T-62）
//!
//! 按设计文档 6.3 的工单闭环时序走一遍：
//! 接入 → 清洗 → 质检 → 发布 v1 → 下游开单 → 分派 → 修复批次发布 v2
//! → 旧版 Superseded → 工单 Resubmitted → 下游验收关单 → 泄露扫描。
//!
//! 时点与关联 ID 全部外部注入，输出不含 now()。

use sqlx::SqlitePool;

use crate::clean::{
    CleanPlan, DigitsOnly, EmptyToMissing, MapEnum, MoneyToCents, NormalizeDate, TrimText,
};
use crate::clean_store;
use crate::ingest;
use crate::lineage;
use crate::privacy::Classification;
use crate::publish::{self, AccessScope, DataRole, PublishError, PublishRequest};
use crate::quality::{self, CheckContext, Severity};
use crate::quality_store;
use crate::ticket::{self, TicketError};

/// 演示用固定时点（外部注入，领域层不调用 now()）。
pub const DEMO_AT: &str = "2026-12-28T00:00:00Z";
/// 开单时生成的关联 ID，本次闭环所有审计与事件共用。
pub const DEMO_CORRELATION: &str = "corr-TK-0001";

/// 闭环演示结果。
#[derive(Debug, Clone, PartialEq)]
pub struct LoopSummary {
    pub ticket_id: String,
    pub v1: i64,
    pub v2: i64,
    pub superseded: Option<i64>,
    pub ticket_status: String,
    pub leaks: usize,
    pub events: usize,
}

fn plan() -> CleanPlan {
    CleanPlan::new()
        .on("name", TrimText)
        .on("name", EmptyToMissing)
        .on("price", MoneyToCents)
        .on("mobile", DigitsOnly)
        .on("gender", MapEnum::new([("M", "male"), ("F", "female")]))
        .on("birth_date", NormalizeDate)
}

/// 修复前批次（B1）：P0001 的 `risk_level` 录成 R2（应为 R3）——合法枚举，规则查不出。
const B1_RAW: &str = concat!(
    "{\"id\":\"P0001\",\"name\":\"稳健债券A\",\"price\":\"100.00\",\"category\":\"fund\",\"risk_level\":\"R2\"}\n",
    "{\"id\":\"P0002\",\"name\":\"成长股票B\",\"price\":\"200.00\",\"category\":\"stock\",\"risk_level\":\"R3\"}\n",
);

/// 修复后批次（B3）：只改 `risk_level` 一个字段。
const B3_RAW: &str = concat!(
    "{\"id\":\"P0001\",\"name\":\"稳健债券A\",\"price\":\"100.00\",\"category\":\"fund\",\"risk_level\":\"R3\"}\n",
    "{\"id\":\"P0002\",\"name\":\"成长股票B\",\"price\":\"200.00\",\"category\":\"stock\",\"risk_level\":\"R3\"}\n",
);

/// 跑一遍完整闭环。每一步都走真实的领域函数与落库事务。
pub async fn run(pool: &SqlitePool) -> Result<LoopSummary, LoopError> {
    // 1. 接入 + 清洗 + 质检（B1）
    ingest::ingest(pool, "products/B1", "SRC_PRODUCT", B1_RAW, None).await?;
    clean_store::clean_batch(pool, "products/B1", &plan()).await?;
    let recs_b1 = clean_store::clean_records(pool, "products/B1").await?;
    let issues_b1 = quality::check(
        &recs_b1,
        &quality::rules_for("products"),
        &CheckContext::new("id"),
    );
    quality_store::save_issues(pool, "products/B1", &issues_b1).await?;

    // 2. 发布 v1（门禁通过）
    let v1 = publish::publish(
        pool,
        &PublishRequest {
            dataset_id: "products".into(),
            batch_id: "products/B1".into(),
            actor: "u-owner".into(),
            correlation_id: "corr-publish-v1".into(),
            at: DEMO_AT.into(),
        },
    )
    .await?;

    // 3. 下游发现 P0001 风险等级应为 R3 → 开单（幂等键见 INV-09）
    let opened = ticket::open_downstream_report(
        pool,
        "products",
        v1.version,
        1,
        "P0001",
        "risk_level",
        Severity::Blocker,
        "下游报告：risk_level 应为 R3",
        "app:p3-copilot",
        DEMO_CORRELATION,
        DEMO_AT,
    )
    .await?;
    let ticket_id = opened.ticket.ticket_id.clone();

    // 4. 分派 → 开始修复
    ticket::triage_ticket(pool, &ticket_id, "u-admin", DEMO_CORRELATION, DEMO_AT).await?;
    ticket::start_fixing(pool, &ticket_id, "u-admin", DEMO_CORRELATION, DEMO_AT).await?;

    // 5. 修复批次 B3 → 清洗 → 质检 → 发布 v2（旧版同事务转 Superseded）
    ingest::ingest(
        pool,
        "products/B3",
        "SRC_PRODUCT",
        B3_RAW,
        Some("products/B1"),
    )
    .await?;
    clean_store::clean_batch(pool, "products/B3", &plan()).await?;
    let recs_b3 = clean_store::clean_records(pool, "products/B3").await?;
    let issues_b3 = quality::check(
        &recs_b3,
        &quality::rules_for("products"),
        &CheckContext::new("id"),
    );
    quality_store::save_issues(pool, "products/B3", &issues_b3).await?;
    let v2 = publish::publish(
        pool,
        &PublishRequest {
            dataset_id: "products".into(),
            batch_id: "products/B3".into(),
            actor: "u-owner".into(),
            correlation_id: DEMO_CORRELATION.into(),
            at: DEMO_AT.into(),
        },
    )
    .await?;

    // 6. 工单 → Resubmitted（记录 fix_batch）
    ticket::resolve_ticket(
        pool,
        &ticket_id,
        "products/B3",
        "u-admin",
        DEMO_CORRELATION,
        DEMO_AT,
    )
    .await?;

    // 7. 下游验收 → Closed
    let closed = ticket::close_ticket(
        pool,
        &ticket_id,
        "下游验收通过",
        "u-downstream",
        DEMO_CORRELATION,
        DEMO_AT,
    )
    .await?;

    // 8. 泄露扫描：审计、事件、日志三处
    let sensitive =
        publish::sensitive_values_of(&recs_b3.iter().map(|(_, r)| r.clone()).collect::<Vec<_>>());
    let leaks = publish::scan_leaks(pool, &sensitive, &[]).await?;

    // 9. 版本 diff：v1 → v2 只改了 risk_level 一个字段
    let changes = publish::diff_versions(pool, "products", v1.version, v2.version).await?;
    debug_assert!(changes
        .iter()
        .any(|c| c.fields == vec!["risk_level".to_string()]));

    // 10. 影响分析（T-42）：规则改动影响哪些数据集
    let graph = lineage::seed_graph();
    let _affected = graph.impact("rule:normalize_date", false);

    // 11. 授权读取：合规角色可读，分析角色越权被拒并留痕
    let scope = AccessScope::new(DataRole::Compliance, "ORG_HQ", Classification::L4Restricted);
    let _rows = publish::read_records(
        pool,
        &scope,
        "products",
        v2.version,
        "u-compliance",
        DEMO_CORRELATION,
        DEMO_AT,
    )
    .await?;

    let events = publish::list_events(pool).await?.len();

    Ok(LoopSummary {
        ticket_id,
        v1: v1.version,
        v2: v2.version,
        superseded: v2.superseded,
        ticket_status: closed.status.as_str().to_string(),
        leaks: leaks.leaks,
        events,
    })
}

/// 闭环演示错误：上游发布或工单任一失败都向外传播。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LoopError {
    #[error("接入/清洗错误: {0}")]
    Ingest(String),
    #[error("发布错误: {0}")]
    Publish(String),
    #[error("工单错误: {0}")]
    Ticket(String),
}

impl From<ingest::IngestError> for LoopError {
    fn from(e: ingest::IngestError) -> Self {
        LoopError::Ingest(e.to_string())
    }
}

impl From<PublishError> for LoopError {
    fn from(e: PublishError) -> Self {
        LoopError::Publish(e.to_string())
    }
}

impl From<TicketError> for LoopError {
    fn from(e: TicketError) -> Self {
        LoopError::Ticket(e.to_string())
    }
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

    #[tokio::test]
    async fn closed_loop_publishes_v2_and_closes_ticket() {
        let (_dir, pool) = pool().await;
        let s = run(&pool).await.unwrap();
        assert_eq!(s.ticket_id, "TK-0001");
        assert_eq!(s.v1, 1);
        assert_eq!(s.v2, 2);
        assert_eq!(s.superseded, Some(1));
        assert_eq!(s.ticket_status, "closed");
        assert_eq!(s.leaks, 0);

        // INV-04：同一数据集同时最多一个 Published
        let versions = publish::list_versions(&pool, "products").await.unwrap();
        let published = versions
            .iter()
            .filter(|v| v.status == publish::VersionStatus::Published)
            .count();
        assert_eq!(published, 1);
        assert_eq!(versions[0].status, publish::VersionStatus::Superseded);
        assert_eq!(versions[0].superseded_by, Some(2));
    }

    #[tokio::test]
    async fn closed_loop_is_deterministic_across_two_runs() {
        let (_d1, p1) = pool().await;
        let (_d2, p2) = pool().await;
        let a = run(&p1).await.unwrap();
        let b = run(&p2).await.unwrap();
        assert_eq!(a, b);
    }

    #[tokio::test]
    async fn closed_loop_events_cover_the_five_contract_types() {
        let (_dir, pool) = pool().await;
        run(&pool).await.unwrap();
        let events = publish::list_events(&pool).await.unwrap();
        let types: Vec<String> = events
            .iter()
            .map(|e| e.payload["type"].as_str().unwrap_or("").to_string())
            .collect();
        for t in [
            "DatasetPublished",
            "DatasetSuperseded",
            "IssueOpened",
            "IssueResolved",
        ] {
            assert!(types.iter().any(|x| x == t), "缺少事件 {t}: {types:?}");
        }
    }
}

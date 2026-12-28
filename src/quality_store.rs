//! quality_store · 质量 Issue 落库与报告读取（T-30 的持久化边界）
//!
//! 把 `quality::check` 的产出写入 `quality_issue`，同一事务内先删后写（重复校验幂等）。
//! 读取按 `(line_no, rule, field)` 升序，与 `QualityReport` 的排序一致。

use sqlx::{Row, SqlitePool};

use crate::ingest::IngestError;
use crate::quality::{Issue, QualityReport, Severity};

/// 写入某批次的全部 Issue（先删后写，幂等）。
pub async fn save_issues(
    pool: &SqlitePool,
    batch_id: &str,
    issues: &[Issue],
) -> Result<usize, IngestError> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM quality_issue WHERE batch_id = ?")
        .bind(batch_id)
        .execute(&mut *tx)
        .await?;
    for i in issues {
        sqlx::query(
            "INSERT INTO quality_issue (batch_id, line_no, rule, field, key, severity, detail) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(batch_id)
        .bind(i.line_no)
        .bind(&i.rule)
        .bind(&i.field)
        .bind(&i.key)
        .bind(i.severity.as_str())
        .bind(&i.detail)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(issues.len())
}

/// 读取某批次的 Issue（按行号、规则、字段升序）。
pub async fn load_issues(pool: &SqlitePool, batch_id: &str) -> Result<Vec<Issue>, IngestError> {
    let rows = sqlx::query(
        "SELECT line_no, rule, field, key, severity, detail FROM quality_issue \
         WHERE batch_id = ? ORDER BY line_no, rule, field",
    )
    .bind(batch_id)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let sev: String = r.get("severity");
        out.push(Issue {
            line_no: r.get("line_no"),
            rule: r.get("rule"),
            field: r.get("field"),
            key: r.get("key"),
            severity: Severity::parse(&sev).unwrap_or(Severity::Blocker),
            detail: r.get("detail"),
        });
    }
    Ok(out)
}

/// 从库中读取 Issue 并构建报告（记录数由调用方给出）。
pub async fn build_report(
    pool: &SqlitePool,
    batch_id: &str,
    records: usize,
) -> Result<QualityReport, IngestError> {
    let issues = load_issues(pool, batch_id).await?;
    Ok(QualityReport::build(batch_id, records, issues))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quality::{check, rules_for, CheckContext};
    use crate::record::{Record, Value};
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

    fn rec(pairs: &[(&str, Value)]) -> Record {
        let mut r = Record::new();
        for (k, v) in pairs {
            r.set(*k, v.clone());
        }
        r
    }

    #[tokio::test]
    async fn save_and_load_issues_roundtrip_is_idempotent() {
        let (_dir, pool) = pool().await;
        let recs = vec![
            (
                1,
                rec(&[
                    ("id", Value::text("P0001")),
                    ("name", Value::text("稳健债券A")),
                    ("price", Value::Money(10000)),
                    ("category", Value::text("fund")),
                ]),
            ),
            (
                2,
                rec(&[
                    ("id", Value::text("P0002")),
                    ("name", Value::text("成长股票B")),
                    ("price", Value::Missing),
                    ("category", Value::text("crypto")),
                ]),
            ),
        ];
        let issues = check(&recs, &rules_for("products"), &CheckContext::new("id"));
        assert!(!issues.is_empty());

        let n1 = save_issues(&pool, "products/B1", &issues).await.unwrap();
        let n2 = save_issues(&pool, "products/B1", &issues).await.unwrap();
        assert_eq!(n1, n2, "重复写入幂等");

        let loaded = load_issues(&pool, "products/B1").await.unwrap();
        assert_eq!(loaded, issues);

        let report = build_report(&pool, "products/B1", recs.len())
            .await
            .unwrap();
        assert!(!report.publishable());
        assert_eq!(report.blocker_count(), issues.len());
    }

    #[tokio::test]
    async fn issue_detail_contains_no_raw_sensitive_value() {
        let (_dir, pool) = pool().await;
        let recs = vec![(
            1,
            rec(&[
                ("id", Value::text("C0001")),
                ("name", Value::text("张三")),
                ("mobile", Value::text("1380000000")), // 10 位，不匹配
                ("gender", Value::text("male")),
            ]),
        )];
        let issues = check(&recs, &rules_for("customers"), &CheckContext::new("id"));
        save_issues(&pool, "customers/B1", &issues).await.unwrap();
        let loaded = load_issues(&pool, "customers/B1").await.unwrap();
        let joined: String = loaded
            .iter()
            .map(|i| format!("{}|{}|{}", i.rule, i.field, i.detail))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !joined.contains("1380000000"),
            "Issue detail 不得含敏感原值"
        );
        assert!(!joined.contains("张三"), "Issue detail 不得含姓名原值");
    }
}

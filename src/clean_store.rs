//! clean_store · 清洗结果落库（阶段 2 的持久化边界）
//!
//! 把 `CleanPlan::apply` 的产出写入 `clean_record` 与 `clean_flag`，同一事务。
//! 幂等：同一批次重复清洗时先删后写，结果一致（INV-03 在存储层的体现）。

use sqlx::{Row, SqlitePool};

use crate::clean::{CleanFlag, CleanPlan};
use crate::ingest::{self, IngestError};
use crate::record::Record;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanedBatch {
    pub batch_id: String,
    pub record_count: usize,
    pub flag_count: usize,
}

/// 读取某批次的原始行并解析为 Record（按行号升序）。
pub async fn load_raw_records(
    pool: &SqlitePool,
    batch_id: &str,
) -> Result<Vec<(i64, Record)>, IngestError> {
    let batch = ingest::get_batch(pool, batch_id)
        .await?
        .ok_or_else(|| IngestError::Storage(format!("批次不存在: {batch_id}")))?;
    let spec = ingest::find_source(&batch.source_id)
        .ok_or_else(|| IngestError::UnknownSource(batch.source_id.clone()))?;
    let rows = ingest::raw_records(pool, batch_id).await?;
    let mut out = Vec::with_capacity(rows.len());
    for (line_no, raw) in rows {
        // CSV 源的 `raw_record.raw` 只存数据行（表头在接入时已剥离），
        // 逐行重解析必须用批次上落库的表头重组「表头 + 单行」，
        // 否则数据行会被当成表头而丢失全部字段（DEFECT-01）。
        let text = match (&batch.csv_header, spec.format) {
            (Some(header), ingest::SourceFormat::Csv) => ingest::csv_line_with_header(header, &raw),
            _ => raw,
        };
        let parsed = ingest::parse_source(spec, &text)?;
        let rec = parsed
            .into_iter()
            .next()
            .map(|p| p.record)
            .unwrap_or_default();
        out.push((line_no, rec));
    }
    Ok(out)
}

/// 对批次执行清洗并落库：clean_record + clean_flag，同一事务。
/// 批次状态从 received → cleaned。
pub async fn clean_batch(
    pool: &SqlitePool,
    batch_id: &str,
    plan: &CleanPlan,
) -> Result<CleanedBatch, IngestError> {
    let records = load_raw_records(pool, batch_id).await?;

    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM clean_record WHERE batch_id = ?")
        .bind(batch_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM clean_flag WHERE batch_id = ?")
        .bind(batch_id)
        .execute(&mut *tx)
        .await?;

    let mut flag_count = 0usize;
    for (line_no, rec) in &records {
        let (cleaned, flags) = plan.apply(rec);
        sqlx::query("INSERT INTO clean_record (batch_id, line_no, payload) VALUES (?, ?, ?)")
            .bind(batch_id)
            .bind(*line_no)
            .bind(cleaned.to_json())
            .execute(&mut *tx)
            .await?;
        for f in &flags {
            sqlx::query(
                "INSERT INTO clean_flag (batch_id, line_no, field, rule, detail) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(batch_id)
            .bind(*line_no)
            .bind(&f.field)
            .bind(&f.rule)
            .bind(&f.detail)
            .execute(&mut *tx)
            .await?;
            flag_count += 1;
        }
    }

    sqlx::query("UPDATE ingest_batch SET status = 'cleaned' WHERE batch_id = ?")
        .bind(batch_id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;

    Ok(CleanedBatch {
        batch_id: batch_id.to_string(),
        record_count: records.len(),
        flag_count,
    })
}

/// 读取某批次的清洗结果（按行号升序）。
pub async fn clean_records(
    pool: &SqlitePool,
    batch_id: &str,
) -> Result<Vec<(i64, Record)>, IngestError> {
    let rows = sqlx::query(
        "SELECT line_no, payload FROM clean_record WHERE batch_id = ? ORDER BY line_no",
    )
    .bind(batch_id)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let line_no: i64 = r.get("line_no");
        let payload: String = r.get("payload");
        let rec = Record::from_json(&payload).map_err(|e| IngestError::Storage(e.to_string()))?;
        out.push((line_no, rec));
    }
    Ok(out)
}

/// 读取某批次的清洗标记（按行号、字段、规则升序）。
pub async fn clean_flags(
    pool: &SqlitePool,
    batch_id: &str,
) -> Result<Vec<(i64, CleanFlag)>, IngestError> {
    let rows = sqlx::query(
        "SELECT line_no, field, rule, detail FROM clean_flag WHERE batch_id = ? \
         ORDER BY line_no, field, rule",
    )
    .bind(batch_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| {
            (
                r.get::<i64, _>("line_no"),
                CleanFlag {
                    field: r.get("field"),
                    rule: r.get("rule"),
                    detail: r.get("detail"),
                },
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clean::{
        DigitsOnly, EmptyToMissing, MapEnum, MoneyToCents, NormalizeDate, TrimText,
    };
    use sqlx::sqlite::SqlitePoolOptions;

    async fn test_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p1.db");
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/001_init.sql"))
            .execute(&pool)
            .await
            .unwrap();
        (dir, pool)
    }

    fn plan() -> CleanPlan {
        CleanPlan::new()
            .on("name", TrimText)
            .on("name", EmptyToMissing)
            .on("birth_date", NormalizeDate)
            .on("price", MoneyToCents)
            .on("amount", MoneyToCents)
            .on("fee", MoneyToCents)
            .on("mobile", DigitsOnly)
            .on("gender", MapEnum::new([("M", "male"), ("F", "female")]))
    }

    #[tokio::test]
    async fn clean_batch_writes_records_and_flags() {
        let (_dir, pool) = test_pool().await;
        let raw = "{\"name\":\" 甲 \",\"birth_date\":\"2026/12/28\",\"price\":\"19.99\",\"mobile\":\"138-0000-0001\",\"gender\":\"M\"}\n";
        ingest::ingest(&pool, "products/B1", "SRC_PRODUCT", raw, None)
            .await
            .unwrap();
        let out = clean_batch(&pool, "products/B1", &plan()).await.unwrap();
        assert_eq!(out.record_count, 1);
        assert_eq!(out.flag_count, 5);

        let recs = clean_records(&pool, "products/B1").await.unwrap();
        assert_eq!(recs[0].1.text("name"), Some("甲"));
        assert_eq!(recs[0].1.get("price").as_money(), Some(1999));
        assert_eq!(recs[0].1.text("gender"), Some("male"));

        let flags = clean_flags(&pool, "products/B1").await.unwrap();
        assert_eq!(flags.len(), 5);
        // 落库读取按 (line_no, field, rule) 升序，确定性
        let rules: Vec<&str> = flags.iter().map(|(_, f)| f.rule.as_str()).collect();
        assert_eq!(
            rules,
            vec![
                "normalize_date",
                "map_enum",
                "digits_only",
                "trim_text",
                "money_to_cents"
            ]
        );

        let b = ingest::get_batch(&pool, "products/B1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(b.status, "cleaned");
    }

    /// DEFECT-01 回归：CSV 源清洗后字段不得丢失（表头随批次落库，逐行重解析时重组）。
    #[tokio::test]
    async fn clean_batch_keeps_csv_fields() {
        let (_dir, pool) = test_pool().await;
        let raw = "txn_id,customer_id,amount,currency,fee\nT000001,C0001,100.00,CNY,1.00\nT000002,C0002,200.00,CNY,2.00\n";
        ingest::ingest(&pool, "transactions/B1", "SRC_TRANSACTION", raw, None)
            .await
            .unwrap();
        let out = clean_batch(&pool, "transactions/B1", &plan())
            .await
            .unwrap();
        assert_eq!(out.record_count, 2);

        let recs = clean_records(&pool, "transactions/B1").await.unwrap();
        assert_eq!(recs[0].0, 2);
        assert_eq!(recs[0].1.text("txn_id"), Some("T000001"));
        assert_eq!(recs[0].1.text("customer_id"), Some("C0001"));
        assert_eq!(recs[0].1.get("amount").as_money(), Some(10000));
        assert_eq!(recs[0].1.get("fee").as_money(), Some(100));
        assert_eq!(recs[1].1.text("txn_id"), Some("T000002"));
    }

    #[tokio::test]
    async fn clean_batch_is_idempotent() {
        let (_dir, pool) = test_pool().await;
        let raw = "{\"name\":\" 甲 \",\"price\":\"19.99\"}\n";
        ingest::ingest(&pool, "products/B1", "SRC_PRODUCT", raw, None)
            .await
            .unwrap();
        let first = clean_batch(&pool, "products/B1", &plan()).await.unwrap();
        let second = clean_batch(&pool, "products/B1", &plan()).await.unwrap();
        assert_eq!(first, second);
        let recs = clean_records(&pool, "products/B1").await.unwrap();
        assert_eq!(recs.len(), 1);
        let flags = clean_flags(&pool, "products/B1").await.unwrap();
        assert_eq!(flags.len(), first.flag_count);
    }
}

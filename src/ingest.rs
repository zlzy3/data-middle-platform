//! ingest · 数据源登记与批次接入（T-10 / T-11 / T-12）
//!
//! 关键顺序：查源 → 算指纹 → 查 (source_id, fingerprint) → 命中返回 Duplicate（不写任何行）
//! → 未命中开事务写批次与原始行。空批次判断放在写库之前，不先写空批次再改状态。
//!
//! 不变量：INV-01 同内容重复接入不产生新记录（UNIQUE(source_id, fingerprint) + 事务）。

use std::fmt;

use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};

use crate::record::{Record, Value};

// ---------------------------------------------------------------------------
// 数据源登记（SOURCES 常量表）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFormat {
    Jsonl,
    Csv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceSpec {
    pub source_id: &'static str,
    pub dataset_id: &'static str,
    pub format: SourceFormat,
    pub org_scope: &'static str,
}

/// 固定数据源登记表。新增源只改这里，不在运行时生成。
pub const SOURCES: &[SourceSpec] = &[
    SourceSpec {
        source_id: "SRC_PRODUCT",
        dataset_id: "products",
        format: SourceFormat::Jsonl,
        org_scope: "ORG_HQ",
    },
    SourceSpec {
        source_id: "SRC_CUSTOMER",
        dataset_id: "customers",
        format: SourceFormat::Jsonl,
        org_scope: "ORG_HQ",
    },
    SourceSpec {
        source_id: "SRC_TRANSACTION",
        dataset_id: "transactions",
        format: SourceFormat::Csv,
        org_scope: "ORG_HQ",
    },
];

pub fn find_source(source_id: &str) -> Option<&'static SourceSpec> {
    SOURCES.iter().find(|s| s.source_id == source_id)
}

// ---------------------------------------------------------------------------
// 指纹（T-10）
// ---------------------------------------------------------------------------

/// FNV-1a 64 位。仅作幂等键，不作安全哈希。
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for b in bytes {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    pub hash: u64,
    pub byte_len: usize,
}

impl Fingerprint {
    pub fn of(bytes: &[u8]) -> Self {
        Self {
            hash: fnv1a64(bytes),
            byte_len: bytes.len(),
        }
    }

    /// 落库用的 16 位十六进制文本。
    pub fn to_hex(&self) -> String {
        format!("{:016x}", self.hash)
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.to_hex(), self.byte_len)
    }
}

// ---------------------------------------------------------------------------
// 批次与结果
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestBatch {
    pub batch_id: String,
    pub source_id: String,
    pub fingerprint: String,
    pub byte_len: i64,
    pub record_count: i64,
    pub status: String,
    pub fix_of: Option<String>,
    /// CSV 源的表头（逗号分隔）。JSONL 源为 `None`。
    ///
    /// 原始行 `raw_record.raw` 只存数据行（不含表头），因此清洗阶段逐行重解析时
    /// 必须带上表头，否则数据行会被当成表头而丢失全部字段（DEFECT-01）。
    pub csv_header: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    Created(IngestBatch),
    Duplicate(IngestBatch),
}

impl IngestOutcome {
    pub fn batch(&self) -> &IngestBatch {
        match self {
            IngestOutcome::Created(b) | IngestOutcome::Duplicate(b) => b,
        }
    }

    pub fn is_duplicate(&self) -> bool {
        matches!(self, IngestOutcome::Duplicate(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IngestError {
    #[error("未知数据源: {0}")]
    UnknownSource(String),
    #[error("空批次：没有可接入的记录")]
    Empty,
    #[error("第 {line_no} 行解析失败: {detail}")]
    Parse { line_no: usize, detail: String },
    #[error("指纹冲突：同指纹但字节长度不同（已有 {existing_len}，本次 {new_len}），需人工确认")]
    FingerprintCollision { existing_len: i64, new_len: i64 },
    #[error("存储错误: {0}")]
    Storage(String),
}

impl From<sqlx::Error> for IngestError {
    fn from(e: sqlx::Error) -> Self {
        IngestError::Storage(e.to_string())
    }
}

// ---------------------------------------------------------------------------
// 解析（T-12）
// ---------------------------------------------------------------------------

/// 一行解析结果：行号（1 起，与文件一致）、原始行文本、结构化记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLine {
    pub line_no: usize,
    pub raw: String,
    pub record: Record,
}

/// JSONL：每个非空行是一个 JSON 对象，行号从 1 起。
pub fn parse_jsonl(raw: &str) -> Result<Vec<ParsedLine>, IngestError> {
    let mut out = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let line_no = idx + 1;
        if line.trim().is_empty() {
            continue;
        }
        let value: serde_json::Value =
            serde_json::from_str(line).map_err(|e| IngestError::Parse {
                line_no,
                detail: format!("非法 JSON: {e}"),
            })?;
        let obj = value.as_object().ok_or_else(|| IngestError::Parse {
            line_no,
            detail: "JSON 行必须是对象".to_string(),
        })?;
        out.push(ParsedLine {
            line_no,
            raw: line.to_string(),
            record: Record::from_json_object(obj),
        });
    }
    Ok(out)
}

/// CSV：表头为第 1 行，数据行号从 2 起，与文件一致。
pub fn parse_csv(raw: &str) -> Result<Vec<ParsedLine>, IngestError> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .flexible(false)
        .from_reader(raw.as_bytes());

    let headers: Vec<String> = reader
        .headers()
        .map_err(|e| IngestError::Parse {
            line_no: 1,
            detail: format!("表头解析失败: {e}"),
        })?
        .iter()
        .map(|h| h.trim().to_string())
        .collect();

    if headers.is_empty() || headers.iter().all(|h| h.is_empty()) {
        return Err(IngestError::Parse {
            line_no: 1,
            detail: "缺少表头".to_string(),
        });
    }

    let mut out = Vec::new();
    for result in reader.records() {
        let rec = result.map_err(|e| {
            let line_no = e.position().map(|p| p.line() as usize).unwrap_or(0);
            IngestError::Parse {
                line_no,
                detail: format!("CSV 行解析失败: {e}"),
            }
        })?;
        let line_no = rec.position().map(|p| p.line() as usize).unwrap_or(0);
        let mut record = Record::new();
        for (i, field) in rec.iter().enumerate() {
            let name = headers
                .get(i)
                .cloned()
                .unwrap_or_else(|| format!("col_{i}"));
            let v = if field.is_empty() {
                Value::Text(String::new())
            } else {
                Value::Text(field.to_string())
            };
            record.set(name, v);
        }
        out.push(ParsedLine {
            line_no,
            raw: rec.iter().collect::<Vec<_>>().join(","),
            record,
        });
    }
    Ok(out)
}

/// 按数据源格式解析。
pub fn parse_source(spec: &SourceSpec, raw: &str) -> Result<Vec<ParsedLine>, IngestError> {
    match spec.format {
        SourceFormat::Jsonl => parse_jsonl(raw),
        SourceFormat::Csv => parse_csv(raw),
    }
}

/// 取 CSV 文本的表头行（第 1 行，原样保留）。
///
/// 表头随批次落库（`ingest_batch.csv_header`），清洗阶段逐行重解析数据行时
/// 用它重组「表头 + 单行」，避免数据行被当成表头（DEFECT-01）。
pub fn csv_header_of(raw: &str) -> Result<String, IngestError> {
    let header = raw.lines().next().unwrap_or("").trim_end_matches('\r');
    if header.trim().is_empty() {
        return Err(IngestError::Parse {
            line_no: 1,
            detail: "缺少表头".to_string(),
        });
    }
    Ok(header.to_string())
}

/// 用已落库的表头重组单行 CSV 文本（表头 + 数据行），供逐行重解析。
pub fn csv_line_with_header(header: &str, data_line: &str) -> String {
    format!("{header}\n{data_line}\n")
}

// ---------------------------------------------------------------------------
// 接入（T-11）
// ---------------------------------------------------------------------------

fn row_to_batch(row: &sqlx::sqlite::SqliteRow) -> IngestBatch {
    IngestBatch {
        batch_id: row.get("batch_id"),
        source_id: row.get("source_id"),
        fingerprint: row.get("fingerprint"),
        byte_len: row.get("byte_len"),
        record_count: row.get("record_count"),
        status: row.get("status"),
        fix_of: row.get("fix_of"),
        csv_header: row.get("csv_header"),
    }
}

async fn find_existing(
    pool: &SqlitePool,
    source_id: &str,
    fingerprint: &str,
) -> Result<Option<IngestBatch>, IngestError> {
    let row = sqlx::query(
        "SELECT batch_id, source_id, fingerprint, byte_len, record_count, status, fix_of, csv_header \
         FROM ingest_batch WHERE source_id = ? AND fingerprint = ?",
    )
    .bind(source_id)
    .bind(fingerprint)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(row_to_batch))
}

/// 幂等接入：查源 → 算指纹 → 查重 → 事务落库。
///
/// - 命中 `(source_id, fingerprint)`：返回 `Duplicate`，不写任何行（INV-01）。
/// - 空批次：`IngestError::Empty`，不写空批次。
/// - 解析失败：批次以 `rejected` 落库（记行号与原因），不落业务表，返回 `Parse`。
pub async fn ingest(
    pool: &SqlitePool,
    batch_id: &str,
    source_id: &str,
    raw: &str,
    fix_of: Option<&str>,
) -> Result<IngestOutcome, IngestError> {
    // 1. 查源
    let spec =
        find_source(source_id).ok_or_else(|| IngestError::UnknownSource(source_id.to_string()))?;

    // 2. 算指纹
    let fp = Fingerprint::of(raw.as_bytes());
    let fp_hex = fp.to_hex();

    // 3. 查重（先查后插有竞态，唯一约束是最后防线）
    if let Some(existing) = find_existing(pool, source_id, &fp_hex).await? {
        if existing.byte_len as usize != fp.byte_len {
            return Err(IngestError::FingerprintCollision {
                existing_len: existing.byte_len,
                new_len: fp.byte_len as i64,
            });
        }
        return Ok(IngestOutcome::Duplicate(existing));
    }

    // 4. 解析
    let parsed = match parse_source(spec, raw) {
        Ok(p) => p,
        Err(e) => {
            // 解析失败：批次 Rejected，记行号与原因，不落业务表
            let _ = sqlx::query(
                "INSERT OR IGNORE INTO ingest_batch \
                 (batch_id, source_id, fingerprint, byte_len, record_count, status, fix_of) \
                 VALUES (?, ?, ?, ?, 0, 'rejected', ?)",
            )
            .bind(batch_id)
            .bind(source_id)
            .bind(&fp_hex)
            .bind(fp.byte_len as i64)
            .bind(fix_of)
            .execute(pool)
            .await;
            return Err(e);
        }
    };

    // 5. 空批次判断放在写库之前
    if parsed.is_empty() {
        return Err(IngestError::Empty);
    }

    // 5b. CSV 源：把表头随批次一起落库，供清洗阶段逐行重解析时复用（DEFECT-01）
    let csv_header = match spec.format {
        SourceFormat::Csv => Some(csv_header_of(raw)?),
        SourceFormat::Jsonl => None,
    };

    // 6. 事务：写 ingest_batch + 批量写 raw_record
    let mut tx = pool.begin().await?;
    let insert_batch = sqlx::query(
        "INSERT INTO ingest_batch \
         (batch_id, source_id, fingerprint, byte_len, record_count, status, fix_of, csv_header) \
         VALUES (?, ?, ?, ?, ?, 'received', ?, ?)",
    )
    .bind(batch_id)
    .bind(source_id)
    .bind(&fp_hex)
    .bind(fp.byte_len as i64)
    .bind(parsed.len() as i64)
    .bind(fix_of)
    .bind(&csv_header)
    .execute(&mut *tx)
    .await;

    if let Err(e) = insert_batch {
        tx.rollback().await.ok();
        // 唯一约束冲突 → 转 Duplicate（并发下的最后防线）
        if is_unique_violation(&e) {
            if let Some(existing) = find_existing(pool, source_id, &fp_hex).await? {
                if existing.byte_len as usize != fp.byte_len {
                    return Err(IngestError::FingerprintCollision {
                        existing_len: existing.byte_len,
                        new_len: fp.byte_len as i64,
                    });
                }
                return Ok(IngestOutcome::Duplicate(existing));
            }
        }
        return Err(IngestError::Storage(e.to_string()));
    }

    for line in &parsed {
        sqlx::query("INSERT INTO raw_record (batch_id, line_no, raw) VALUES (?, ?, ?)")
            .bind(batch_id)
            .bind(line.line_no as i64)
            .bind(&line.raw)
            .execute(&mut *tx)
            .await?;
    }

    tx.commit().await?;

    Ok(IngestOutcome::Created(IngestBatch {
        batch_id: batch_id.to_string(),
        source_id: source_id.to_string(),
        fingerprint: fp_hex,
        byte_len: fp.byte_len as i64,
        record_count: parsed.len() as i64,
        status: "received".to_string(),
        fix_of: fix_of.map(|s| s.to_string()),
        csv_header,
    }))
}

fn is_unique_violation(e: &sqlx::Error) -> bool {
    match e {
        sqlx::Error::Database(db) => db.is_unique_violation(),
        _ => false,
    }
}

/// 读取某批次的原始行（按行号升序）。
pub async fn raw_records(
    pool: &SqlitePool,
    batch_id: &str,
) -> Result<Vec<(i64, String)>, IngestError> {
    let rows =
        sqlx::query("SELECT line_no, raw FROM raw_record WHERE batch_id = ? ORDER BY line_no")
            .bind(batch_id)
            .fetch_all(pool)
            .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get::<i64, _>("line_no"), r.get::<String, _>("raw")))
        .collect())
}

/// 读取某批次元数据。
pub async fn get_batch(
    pool: &SqlitePool,
    batch_id: &str,
) -> Result<Option<IngestBatch>, IngestError> {
    let row = sqlx::query(
        "SELECT batch_id, source_id, fingerprint, byte_len, record_count, status, fix_of, csv_header \
         FROM ingest_batch WHERE batch_id = ?",
    )
    .bind(batch_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(row_to_batch))
}

/// 批次列表（按 batch_id 升序，确定性）。
pub async fn list_batches(pool: &SqlitePool) -> Result<Vec<IngestBatch>, IngestError> {
    let rows = sqlx::query(
        "SELECT batch_id, source_id, fingerprint, byte_len, record_count, status, fix_of, csv_header \
         FROM ingest_batch ORDER BY batch_id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(row_to_batch).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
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

    // ---- T-10 指纹 ----

    #[test]
    fn fnv1a64_matches_official_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn fingerprint_records_byte_len() {
        let fp = Fingerprint::of(b"abc");
        assert_eq!(fp.byte_len, 3);
        assert_eq!(fp.to_hex().len(), 16);
    }

    #[test]
    fn fingerprint_is_stable_and_content_sensitive() {
        assert_eq!(Fingerprint::of(b"x"), Fingerprint::of(b"x"));
        assert_ne!(Fingerprint::of(b"x"), Fingerprint::of(b"y"));
    }

    #[test]
    fn fingerprint_hex_is_lowercase_16_chars() {
        let hex = Fingerprint::of(b"hello").to_hex();
        assert!(hex
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(hex.len(), 16);
    }

    // ---- T-12 解析 ----

    #[test]
    fn parse_jsonl_keeps_line_numbers() {
        let raw = "{\"id\":\"P1\"}\n\n{\"id\":\"P2\"}\n";
        let lines = parse_jsonl(raw).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].line_no, 1);
        assert_eq!(lines[1].line_no, 3);
        assert_eq!(lines[0].record.text("id"), Some("P1"));
    }

    #[test]
    fn parse_jsonl_reports_bad_line() {
        let raw = "{\"id\":\"P1\"}\nnot json\n";
        let err = parse_jsonl(raw).unwrap_err();
        match err {
            IngestError::Parse { line_no, .. } => assert_eq!(line_no, 2),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn parse_csv_header_is_line_one() {
        let raw = "id,name\nP1,甲\nP2,乙\n";
        let lines = parse_csv(raw).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].line_no, 2);
        assert_eq!(lines[1].line_no, 3);
        assert_eq!(lines[0].record.text("name"), Some("甲"));
    }

    #[test]
    fn parse_csv_rejects_ragged_row() {
        let raw = "id,name\nP1,甲,多余\n";
        assert!(matches!(parse_csv(raw), Err(IngestError::Parse { .. })));
    }

    #[test]
    fn empty_input_is_empty_not_error() {
        assert!(parse_jsonl("").unwrap().is_empty());
        assert!(parse_jsonl("\n\n").unwrap().is_empty());
    }

    // ---- T-11 接入 ----

    #[tokio::test]
    async fn ingest_creates_batch_and_raw_records() {
        let (_dir, pool) = test_pool().await;
        let raw = "{\"id\":\"P1\"}\n{\"id\":\"P2\"}\n";
        let out = ingest(&pool, "products/B1", "SRC_PRODUCT", raw, None)
            .await
            .unwrap();
        assert!(matches!(out, IngestOutcome::Created(_)));
        let b = out.batch();
        assert_eq!(b.record_count, 2);
        assert_eq!(b.status, "received");
        let rows = raw_records(&pool, "products/B1").await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, 1);
        assert_eq!(rows[1].0, 2);
    }

    #[tokio::test]
    async fn duplicate_batch_is_idempotent() {
        let (_dir, pool) = test_pool().await;
        let raw = "{\"id\":\"P1\"}\n";
        let first = ingest(&pool, "products/B1", "SRC_PRODUCT", raw, None)
            .await
            .unwrap();
        assert!(matches!(first, IngestOutcome::Created(_)));
        let second = ingest(&pool, "products/B1-again", "SRC_PRODUCT", raw, None)
            .await
            .unwrap();
        assert!(matches!(second, IngestOutcome::Duplicate(_)));
        assert_eq!(second.batch().batch_id, "products/B1");
        // 不产生新记录
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM raw_record")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
        let batches: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ingest_batch")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(batches, 1);
    }

    #[tokio::test]
    async fn empty_batch_is_rejected_without_writing() {
        let (_dir, pool) = test_pool().await;
        let err = ingest(&pool, "products/B0", "SRC_PRODUCT", "\n\n", None)
            .await
            .unwrap_err();
        assert_eq!(err, IngestError::Empty);
        let batches: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ingest_batch")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(batches, 0);
    }

    #[tokio::test]
    async fn unknown_source_is_rejected() {
        let (_dir, pool) = test_pool().await;
        let err = ingest(&pool, "x/B1", "SRC_NOPE", "{\"id\":\"P1\"}\n", None)
            .await
            .unwrap_err();
        assert_eq!(err, IngestError::UnknownSource("SRC_NOPE".into()));
    }

    #[tokio::test]
    async fn parse_error_marks_batch_rejected_and_writes_no_raw() {
        let (_dir, pool) = test_pool().await;
        let raw = "{\"id\":\"P1\"}\nbad\n";
        let err = ingest(&pool, "products/B1", "SRC_PRODUCT", raw, None)
            .await
            .unwrap_err();
        assert!(matches!(err, IngestError::Parse { line_no: 2, .. }));
        let b = get_batch(&pool, "products/B1").await.unwrap().unwrap();
        assert_eq!(b.status, "rejected");
        assert_eq!(b.record_count, 0);
        let raws: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM raw_record")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(raws, 0);
    }

    #[tokio::test]
    async fn csv_source_ingests_with_line_numbers() {
        let (_dir, pool) = test_pool().await;
        let raw = "id,amount\nT1,100\nT2,200\n";
        let out = ingest(&pool, "transactions/B1", "SRC_TRANSACTION", raw, None)
            .await
            .unwrap();
        assert_eq!(out.batch().record_count, 2);
        let rows = raw_records(&pool, "transactions/B1").await.unwrap();
        assert_eq!(rows[0].0, 2);
        assert_eq!(rows[1].0, 3);
    }

    #[tokio::test]
    async fn fix_of_is_recorded() {
        let (_dir, pool) = test_pool().await;
        let raw = "{\"id\":\"P1\"}\n";
        let out = ingest(
            &pool,
            "products/B3",
            "SRC_PRODUCT",
            raw,
            Some("products/B1"),
        )
        .await
        .unwrap();
        assert_eq!(out.batch().fix_of.as_deref(), Some("products/B1"));
    }
}

//! publish · 版本状态机、权限、审计与发布事务（T-50 / T-51 / T-52 / T-53）
//!
//! 状态机：`Draft → Published`；`Published → Superseded | Withdrawn`；其余非法。
//! 权限：`authorize(scope, dataset)` 先判 Published，再判分级，再判机构。
//! 审计：`AuditRecord{correlation_id, actor, action, target, at}`，**无 value 字段**；
//! 读取先 `authorize`，通过才读；不通过写 `action="deny"` 审计后返回错误（INV-08）。
//! 发布事务：读报告 → 门禁 → 查现行版本 → 旧版本转 Superseded 并写 `superseded_by`
//! → 插入新版本 → 写审计，全程一个事务（INV-04 / INV-05）。
//! 读取：一律返回掩码值（INV-07）。

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};

use crate::clean_store;
use crate::ingest;
use crate::lineage;
use crate::master::{self, OrgScope};
use crate::privacy::{self, Classification};
use crate::record::Record;

// ---------------------------------------------------------------------------
// 数据角色与访问范围
// ---------------------------------------------------------------------------

/// 数据角色（`DataRole`）。角色枚举只增不改，不复用业务 Role。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DataRole {
    Analyst,
    Compliance,
    DataEngineer,
    DataOwner,
    Admin,
    Auditor,
}

impl DataRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            DataRole::Analyst => "analyst",
            DataRole::Compliance => "compliance",
            DataRole::DataEngineer => "data_engineer",
            DataRole::DataOwner => "data_owner",
            DataRole::Admin => "admin",
            DataRole::Auditor => "auditor",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "analyst" => Some(DataRole::Analyst),
            "compliance" => Some(DataRole::Compliance),
            "data_engineer" => Some(DataRole::DataEngineer),
            "data_owner" => Some(DataRole::DataOwner),
            "admin" => Some(DataRole::Admin),
            "auditor" => Some(DataRole::Auditor),
            _ => None,
        }
    }

    /// 是否允许发布 / 撤回（数据 Owner、管理员）。
    pub fn can_publish(&self) -> bool {
        matches!(self, DataRole::DataOwner | DataRole::Admin)
    }
}

/// 访问范围：角色 + 机构范围 + 最高可见分级。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessScope {
    pub role: DataRole,
    pub org_scope: String,
    pub max_level: Classification,
}

impl AccessScope {
    pub fn new(role: DataRole, org_scope: impl Into<String>, max_level: Classification) -> Self {
        Self {
            role,
            org_scope: org_scope.into(),
            max_level,
        }
    }
}

/// 数据集访问元信息（来自 `dataset_version` 的现行版本）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatasetMeta {
    pub dataset_id: String,
    pub status: VersionStatus,
    pub classification: Classification,
    pub org_scope: String,
}

/// 越权原因。`reason` 用于审计与错误信息，不含敏感原值。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AccessDenied {
    #[error("数据集未发布")]
    NotPublished,
    #[error("分级超出可见范围")]
    ClassificationExceeded,
    #[error("机构范围不匹配")]
    OrgScopeMismatch,
    #[error("角色无权执行该操作")]
    RoleNotAllowed,
}

impl AccessDenied {
    pub fn reason(&self) -> &'static str {
        match self {
            AccessDenied::NotPublished => "not_published",
            AccessDenied::ClassificationExceeded => "classification_exceeded",
            AccessDenied::OrgScopeMismatch => "org_scope_mismatch",
            AccessDenied::RoleNotAllowed => "role_not_allowed",
        }
    }
}

/// 权限判定：**先判 Published，再判分级，再判机构**。
pub fn authorize(scope: &AccessScope, dataset: &DatasetMeta) -> Result<(), AccessDenied> {
    if dataset.status != VersionStatus::Published {
        return Err(AccessDenied::NotPublished);
    }
    if scope.max_level < dataset.classification {
        return Err(AccessDenied::ClassificationExceeded);
    }
    if scope.org_scope != dataset.org_scope {
        return Err(AccessDenied::OrgScopeMismatch);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 版本状态机（T-50）
// ---------------------------------------------------------------------------

/// 数据集版本状态。`Superseded` / `Withdrawn` 为终态，不可回到 `Published`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VersionStatus {
    Draft,
    Published,
    Superseded,
    Withdrawn,
}

impl VersionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            VersionStatus::Draft => "draft",
            VersionStatus::Published => "published",
            VersionStatus::Superseded => "superseded",
            VersionStatus::Withdrawn => "withdrawn",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "draft" => Some(VersionStatus::Draft),
            "published" => Some(VersionStatus::Published),
            "superseded" => Some(VersionStatus::Superseded),
            "withdrawn" => Some(VersionStatus::Withdrawn),
            _ => None,
        }
    }

    /// 状态机：穷尽 match，新增状态编译器会提醒补全。
    pub fn can_transition(&self, to: VersionStatus) -> bool {
        match self {
            VersionStatus::Draft => matches!(to, VersionStatus::Published),
            VersionStatus::Published => {
                matches!(to, VersionStatus::Superseded | VersionStatus::Withdrawn)
            }
            VersionStatus::Superseded => false,
            VersionStatus::Withdrawn => false,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, VersionStatus::Superseded | VersionStatus::Withdrawn)
    }
}

// ---------------------------------------------------------------------------
// 审计（T-52）
// ---------------------------------------------------------------------------

/// 审计记录。**没有 value 字段**——不是「不写」，是「没地方写」。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditRecord {
    pub correlation_id: String,
    pub actor: String,
    /// publish | read | deny | open_ticket | close_ticket
    pub action: String,
    /// products/v1 或 products/B1#line=3
    pub target: String,
    /// 外部注入的固定时点
    pub at: String,
}

/// 写一条审计（独立事务）。
pub async fn write_audit(pool: &SqlitePool, rec: &AuditRecord) -> Result<(), PublishError> {
    let mut tx = pool.begin().await?;
    insert_audit(&mut tx, rec).await?;
    tx.commit().await?;
    Ok(())
}

async fn insert_audit(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    rec: &AuditRecord,
) -> Result<(), PublishError> {
    sqlx::query(
        "INSERT INTO audit_record (correlation_id, actor, action, target, at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&rec.correlation_id)
    .bind(&rec.actor)
    .bind(&rec.action)
    .bind(&rec.target)
    .bind(&rec.at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// 读取审计（按 audit_id 升序）。
pub async fn list_audit(
    pool: &SqlitePool,
    correlation_id: Option<&str>,
) -> Result<Vec<AuditRecord>, PublishError> {
    let rows = match correlation_id {
        Some(c) => {
            sqlx::query(
                "SELECT correlation_id, actor, action, target, at FROM audit_record \
                 WHERE correlation_id = ? ORDER BY audit_id",
            )
            .bind(c)
            .fetch_all(pool)
            .await?
        }
        None => {
            sqlx::query(
                "SELECT correlation_id, actor, action, target, at FROM audit_record \
                 ORDER BY audit_id",
            )
            .fetch_all(pool)
            .await?
        }
    };
    Ok(rows
        .into_iter()
        .map(|r| AuditRecord {
            correlation_id: r.get("correlation_id"),
            actor: r.get("actor"),
            action: r.get("action"),
            target: r.get("target"),
            at: r.get("at"),
        })
        .collect())
}

// ---------------------------------------------------------------------------
// 事件信封
// ---------------------------------------------------------------------------

/// 领域事件信封。载荷只含引用与标识，不含敏感原值。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub event_id: String,
    pub occurred_at: String,
    pub correlation_id: String,
    pub schema_version: i64,
    pub payload: serde_json::Value,
}

/// 当前事件契约版本。
pub const SCHEMA_VERSION: i64 = 1;

/// 写一条事件到 outbox（同一事务内调用）。
pub async fn insert_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    env: &EventEnvelope,
) -> Result<(), PublishError> {
    sqlx::query(
        "INSERT INTO event_outbox (event_id, occurred_at, correlation_id, schema_version, payload) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&env.event_id)
    .bind(&env.occurred_at)
    .bind(&env.correlation_id)
    .bind(env.schema_version)
    .bind(env.payload.to_string())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// 读取 outbox（按 event_id 升序）。
pub async fn list_events(pool: &SqlitePool) -> Result<Vec<EventEnvelope>, PublishError> {
    let rows = sqlx::query(
        "SELECT event_id, occurred_at, correlation_id, schema_version, payload \
         FROM event_outbox ORDER BY event_id",
    )
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let payload: String = r.get("payload");
        out.push(EventEnvelope {
            event_id: r.get("event_id"),
            occurred_at: r.get("occurred_at"),
            correlation_id: r.get("correlation_id"),
            schema_version: r.get("schema_version"),
            payload: serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null),
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 错误
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PublishError {
    #[error("门禁未通过：{blockers} 个 Blocker")]
    GateRejected { blockers: usize },
    #[error("批次不存在: {0}")]
    BatchNotFound(String),
    #[error("数据集不存在: {0}")]
    DatasetNotFound(String),
    #[error("版本不存在: {dataset_id}/v{version}")]
    VersionNotFound { dataset_id: String, version: i64 },
    #[error("非法状态迁移: {from} → {to}")]
    IllegalTransition { from: String, to: String },
    #[error("机构范围冲突: 期望 {expected}，发现 {found}")]
    OrgScopeConflict { expected: String, found: String },
    #[error("越权: {0}")]
    Denied(AccessDenied),
    #[error("并发发布冲突：同一数据集已有 Published 版本")]
    ConcurrentPublish,
    #[error("存储错误: {0}")]
    Storage(String),
}

impl From<sqlx::Error> for PublishError {
    fn from(e: sqlx::Error) -> Self {
        PublishError::Storage(e.to_string())
    }
}

impl From<ingest::IngestError> for PublishError {
    fn from(e: ingest::IngestError) -> Self {
        PublishError::Storage(e.to_string())
    }
}

impl From<master::MasterError> for PublishError {
    fn from(e: master::MasterError) -> Self {
        match e {
            master::MasterError::OrgScopeConflict { expected, found } => {
                PublishError::OrgScopeConflict { expected, found }
            }
            other => PublishError::Storage(other.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// 版本读取
// ---------------------------------------------------------------------------

/// 一个数据集版本行。
#[derive(Debug, Clone, PartialEq)]
pub struct DatasetVersion {
    pub dataset_id: String,
    pub version: i64,
    pub batch_id: String,
    pub status: VersionStatus,
    pub record_count: i64,
    pub pass_rate: f64,
    pub classification: Classification,
    pub org_scope: String,
    pub published_by: Option<String>,
    pub superseded_by: Option<i64>,
}

fn row_to_version(r: &sqlx::sqlite::SqliteRow) -> DatasetVersion {
    let status: String = r.get("status");
    let class: String = r.get("classification");
    DatasetVersion {
        dataset_id: r.get("dataset_id"),
        version: r.get("version"),
        batch_id: r.get("batch_id"),
        status: VersionStatus::parse(&status).unwrap_or(VersionStatus::Draft),
        record_count: r.get("record_count"),
        pass_rate: r.get("pass_rate"),
        classification: Classification::parse(&class).unwrap_or(Classification::L2Internal),
        org_scope: r.get("org_scope"),
        published_by: r.get("published_by"),
        superseded_by: r.get("superseded_by"),
    }
}

/// 某数据集的全部版本（按 version 升序）。
pub async fn list_versions(
    pool: &SqlitePool,
    dataset_id: &str,
) -> Result<Vec<DatasetVersion>, PublishError> {
    let rows = sqlx::query(
        "SELECT dataset_id, version, batch_id, status, record_count, pass_rate, \
         classification, org_scope, published_by, superseded_by \
         FROM dataset_version WHERE dataset_id = ? ORDER BY version",
    )
    .bind(dataset_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(row_to_version).collect())
}

/// 某数据集的现行（Published）版本。
pub async fn current_version(
    pool: &SqlitePool,
    dataset_id: &str,
) -> Result<Option<DatasetVersion>, PublishError> {
    let row = sqlx::query(
        "SELECT dataset_id, version, batch_id, status, record_count, pass_rate, \
         classification, org_scope, published_by, superseded_by \
         FROM dataset_version WHERE dataset_id = ? AND status = 'published'",
    )
    .bind(dataset_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(row_to_version))
}

/// 全部数据集的现行版本（按 dataset_id 升序）。
pub async fn current_versions(pool: &SqlitePool) -> Result<Vec<DatasetVersion>, PublishError> {
    let rows = sqlx::query(
        "SELECT dataset_id, version, batch_id, status, record_count, pass_rate, \
         classification, org_scope, published_by, superseded_by \
         FROM dataset_version WHERE status = 'published' ORDER BY dataset_id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(row_to_version).collect())
}

/// 记录主键字段名（按数据集固定）。
pub fn key_field_for(dataset_id: &str) -> &'static str {
    match dataset_id {
        "transactions" => "txn_id",
        _ => "id",
    }
}

fn record_key(rec: &Record, key_field: &str) -> String {
    match rec.get(key_field) {
        crate::record::Value::Text(s) => s.clone(),
        crate::record::Value::Int(i) => i.to_string(),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// 发布（T-51）
// ---------------------------------------------------------------------------

/// 发布请求。时点与关联 ID 由调用方注入（领域层不调用 now()）。
#[derive(Debug, Clone)]
pub struct PublishRequest {
    pub dataset_id: String,
    pub batch_id: String,
    pub actor: String,
    pub correlation_id: String,
    pub at: String,
}

/// 发布结果。
#[derive(Debug, Clone, PartialEq)]
pub struct PublishOutcome {
    pub dataset_id: String,
    pub version: i64,
    pub superseded: Option<i64>,
    pub record_count: i64,
    pub pass_rate: f64,
}

/// 发布：读报告 → 门禁 → 查现行版本 → 旧版本转 Superseded 并写 `superseded_by`
/// → 插入新版本 → 写审计，**全程一个事务**。
///
/// - 门禁：`QualityReport::publishable()` 为假 → `GateRejected`，不建版本（E4）。
/// - INV-12：批次内 `org_scope` 必须单值，且与源登记一致。
/// - INV-04：部分唯一索引 `one_published_per_dataset` 兜底；冲突转 `ConcurrentPublish`。
/// - INV-05：旧版本同事务转 Superseded 并写 `superseded_by`。
/// - INV-11：`dataset_record` 写 `origin_source / origin_batch / origin_line`。
pub async fn publish(
    pool: &SqlitePool,
    req: &PublishRequest,
) -> Result<PublishOutcome, PublishError> {
    let batch = ingest::get_batch(pool, &req.batch_id)
        .await?
        .ok_or_else(|| PublishError::BatchNotFound(req.batch_id.clone()))?;
    let spec = ingest::find_source(&batch.source_id)
        .ok_or_else(|| PublishError::BatchNotFound(req.batch_id.clone()))?;

    let records = clean_store::clean_records(pool, &req.batch_id).await?;
    let report = crate::quality_store::build_report(pool, &req.batch_id, records.len()).await?;

    // 门禁（INV-02 / E4）
    if !report.publishable() {
        return Err(PublishError::GateRejected {
            blockers: report.blocker_count(),
        });
    }

    // INV-12：机构范围单值
    let recs: Vec<Record> = records.iter().map(|(_, r)| r.clone()).collect();
    let expected = OrgScope::new(spec.org_scope)?;
    master::check_org_scope(&recs, &expected)?;
    let org_scope = master::infer_org_scope(&recs)?
        .unwrap_or_else(|| expected.clone())
        .as_str()
        .to_string();

    let classification = privacy::dataset_classification(&recs);
    let key_field = key_field_for(&req.dataset_id);

    let mut tx = pool.begin().await?;

    // 查现行版本
    let current = sqlx::query(
        "SELECT version FROM dataset_version WHERE dataset_id = ? AND status = 'published'",
    )
    .bind(&req.dataset_id)
    .fetch_optional(&mut *tx)
    .await?;
    let superseded: Option<i64> = current.map(|r| r.get("version"));

    // 新版本号 = max(version) + 1
    let max_row = sqlx::query(
        "SELECT COALESCE(MAX(version), 0) AS v FROM dataset_version WHERE dataset_id = ?",
    )
    .bind(&req.dataset_id)
    .fetch_one(&mut *tx)
    .await?;
    let max_version: i64 = max_row.get("v");
    let new_version = max_version + 1;

    // 旧版本转 Superseded 并写 superseded_by（INV-05）
    if let Some(old) = superseded {
        let res = sqlx::query(
            "UPDATE dataset_version SET status = 'superseded', superseded_by = ? \
             WHERE dataset_id = ? AND version = ? AND status = 'published'",
        )
        .bind(new_version)
        .bind(&req.dataset_id)
        .bind(old)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() != 1 {
            return Err(PublishError::ConcurrentPublish);
        }
    }

    // 插入新版本（INV-04 由部分唯一索引兜底）
    let insert = sqlx::query(
        "INSERT INTO dataset_version (dataset_id, version, batch_id, status, record_count, \
         pass_rate, classification, org_scope, published_by, superseded_by) \
         VALUES (?, ?, ?, 'published', ?, ?, ?, ?, ?, NULL)",
    )
    .bind(&req.dataset_id)
    .bind(new_version)
    .bind(&req.batch_id)
    .bind(records.len() as i64)
    .bind(report.pass_rate())
    .bind(classification.as_str())
    .bind(&org_scope)
    .bind(&req.actor)
    .execute(&mut *tx)
    .await;
    if let Err(e) = insert {
        let msg = e.to_string();
        if msg.contains("UNIQUE") || msg.contains("unique") {
            return Err(PublishError::ConcurrentPublish);
        }
        return Err(PublishError::Storage(msg));
    }

    // 发布快照（INV-11：origin_*）
    for (line_no, rec) in &records {
        let key = record_key(rec, key_field);
        sqlx::query(
            "INSERT INTO dataset_record (dataset_id, version, record_key, payload, \
             origin_source, origin_batch, origin_line) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&req.dataset_id)
        .bind(new_version)
        .bind(&key)
        .bind(rec.to_json())
        .bind(&batch.source_id)
        .bind(&req.batch_id)
        .bind(*line_no)
        .execute(&mut *tx)
        .await?;
    }

    // 审计
    insert_audit(
        &mut tx,
        &AuditRecord {
            correlation_id: req.correlation_id.clone(),
            actor: req.actor.clone(),
            action: "publish".to_string(),
            target: format!("{}/v{}", req.dataset_id, new_version),
            at: req.at.clone(),
        },
    )
    .await?;

    // 事件：DatasetPublished + DatasetSuperseded
    insert_event(
        &mut tx,
        &EventEnvelope {
            event_id: format!("evt-{}-v{}-published", req.dataset_id, new_version),
            occurred_at: req.at.clone(),
            correlation_id: req.correlation_id.clone(),
            schema_version: SCHEMA_VERSION,
            payload: serde_json::json!({
                "type": "DatasetPublished",
                "dataset_id": req.dataset_id,
                "version": new_version,
            }),
        },
    )
    .await?;
    if let Some(old) = superseded {
        insert_event(
            &mut tx,
            &EventEnvelope {
                event_id: format!("evt-{}-v{}-superseded", req.dataset_id, old),
                occurred_at: req.at.clone(),
                correlation_id: req.correlation_id.clone(),
                schema_version: SCHEMA_VERSION,
                payload: serde_json::json!({
                    "type": "DatasetSuperseded",
                    "dataset_id": req.dataset_id,
                    "version": old,
                    "by_version": new_version,
                }),
            },
        )
        .await?;
    }

    tx.commit().await?;

    Ok(PublishOutcome {
        dataset_id: req.dataset_id.clone(),
        version: new_version,
        superseded,
        record_count: records.len() as i64,
        pass_rate: report.pass_rate(),
    })
}

/// 撤回现行版本：`Published → Withdrawn`，写审计与 `DatasetWithdrawn` 事件。
pub async fn withdraw(
    pool: &SqlitePool,
    dataset_id: &str,
    actor: &str,
    correlation_id: &str,
    at: &str,
) -> Result<DatasetVersion, PublishError> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query(
        "SELECT dataset_id, version, batch_id, status, record_count, pass_rate, \
         classification, org_scope, published_by, superseded_by \
         FROM dataset_version WHERE dataset_id = ? AND status = 'published'",
    )
    .bind(dataset_id)
    .fetch_optional(&mut *tx)
    .await?;
    let cur = row
        .as_ref()
        .map(row_to_version)
        .ok_or_else(|| PublishError::DatasetNotFound(dataset_id.to_string()))?;

    if !cur.status.can_transition(VersionStatus::Withdrawn) {
        return Err(PublishError::IllegalTransition {
            from: cur.status.as_str().to_string(),
            to: VersionStatus::Withdrawn.as_str().to_string(),
        });
    }

    sqlx::query(
        "UPDATE dataset_version SET status = 'withdrawn' \
         WHERE dataset_id = ? AND version = ? AND status = 'published'",
    )
    .bind(dataset_id)
    .bind(cur.version)
    .execute(&mut *tx)
    .await?;

    insert_audit(
        &mut tx,
        &AuditRecord {
            correlation_id: correlation_id.to_string(),
            actor: actor.to_string(),
            action: "withdraw".to_string(),
            target: format!("{dataset_id}/v{}", cur.version),
            at: at.to_string(),
        },
    )
    .await?;

    insert_event(
        &mut tx,
        &EventEnvelope {
            event_id: format!("evt-{dataset_id}-v{}-withdrawn", cur.version),
            occurred_at: at.to_string(),
            correlation_id: correlation_id.to_string(),
            schema_version: SCHEMA_VERSION,
            payload: serde_json::json!({
                "type": "DatasetWithdrawn",
                "dataset_id": dataset_id,
                "version": cur.version,
            }),
        },
    )
    .await?;

    tx.commit().await?;

    let mut out = cur;
    out.status = VersionStatus::Withdrawn;
    Ok(out)
}

// ---------------------------------------------------------------------------
// 读取（T-52）：先 authorize，通过才读；不通过写 deny 审计
// ---------------------------------------------------------------------------

/// 读取某版本记录（掩码后）。**先 authorize，通过才读**；不通过写 `deny` 审计后返回错误。
///
/// 返回 `(record_key, 掩码后的 Record)`，按 `record_key` 升序。
pub async fn read_records(
    pool: &SqlitePool,
    scope: &AccessScope,
    dataset_id: &str,
    version: i64,
    actor: &str,
    correlation_id: &str,
    at: &str,
) -> Result<Vec<(String, Record)>, PublishError> {
    let row = sqlx::query(
        "SELECT dataset_id, version, batch_id, status, record_count, pass_rate, \
         classification, org_scope, published_by, superseded_by \
         FROM dataset_version WHERE dataset_id = ? AND version = ?",
    )
    .bind(dataset_id)
    .bind(version)
    .fetch_optional(pool)
    .await?;
    let meta = row
        .as_ref()
        .map(row_to_version)
        .ok_or_else(|| PublishError::VersionNotFound {
            dataset_id: dataset_id.to_string(),
            version,
        })?;

    let access = DatasetMeta {
        dataset_id: meta.dataset_id.clone(),
        status: meta.status,
        classification: meta.classification,
        org_scope: meta.org_scope.clone(),
    };

    if let Err(denied) = authorize(scope, &access) {
        // 拒绝也留痕（INV-08）
        write_audit(
            pool,
            &AuditRecord {
                correlation_id: correlation_id.to_string(),
                actor: actor.to_string(),
                action: "deny".to_string(),
                target: format!("{dataset_id}/v{version}"),
                at: at.to_string(),
            },
        )
        .await?;
        return Err(PublishError::Denied(denied));
    }

    let rows = sqlx::query(
        "SELECT record_key, payload FROM dataset_record \
         WHERE dataset_id = ? AND version = ? ORDER BY record_key",
    )
    .bind(dataset_id)
    .bind(version)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let key: String = r.get("record_key");
        let payload: String = r.get("payload");
        let rec = Record::from_json(&payload).unwrap_or_default();
        out.push((key, privacy::mask_record(&rec)));
    }

    write_audit(
        pool,
        &AuditRecord {
            correlation_id: correlation_id.to_string(),
            actor: actor.to_string(),
            action: "read".to_string(),
            target: format!("{dataset_id}/v{version}"),
            at: at.to_string(),
        },
    )
    .await?;

    Ok(out)
}

/// 读取某版本记录（不掩码，仅内部/测试用；对外一律走 [`read_records`]）。
pub async fn read_records_raw(
    pool: &SqlitePool,
    dataset_id: &str,
    version: i64,
) -> Result<Vec<(String, Record)>, PublishError> {
    let rows = sqlx::query(
        "SELECT record_key, payload FROM dataset_record \
         WHERE dataset_id = ? AND version = ? ORDER BY record_key",
    )
    .bind(dataset_id)
    .bind(version)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let key: String = r.get("record_key");
            let payload: String = r.get("payload");
            (key, Record::from_json(&payload).unwrap_or_default())
        })
        .collect())
}

/// 版本间 diff（T-42 的持久化入口）：读两个版本的快照并做双指针归并。
pub async fn diff_versions(
    pool: &SqlitePool,
    dataset_id: &str,
    from: i64,
    to: i64,
) -> Result<Vec<lineage::Change>, PublishError> {
    let before = read_records_raw(pool, dataset_id, from).await?;
    let after = read_records_raw(pool, dataset_id, to).await?;
    Ok(lineage::diff(&before, &after))
}

// ---------------------------------------------------------------------------
// 泄露扫描（T-53）
// ---------------------------------------------------------------------------

/// 泄露扫描结果。`leaks == 0` 为通过。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeakReport {
    pub leaks: usize,
    /// 命中位置（表名 + 主键），不含原值本身。
    pub hits: Vec<String>,
}

/// 扫描审计、事件、日志三处，统计敏感原值出现次数（INV-07）。
///
/// `sensitive_values` 为需要确认「绝不出现」的原值集合（如手机号、身份证号、姓名）。
/// 命中只报告位置，不回显原值。
pub async fn scan_leaks(
    pool: &SqlitePool,
    sensitive_values: &[String],
    logs: &[String],
) -> Result<LeakReport, PublishError> {
    let mut hits: Vec<String> = Vec::new();
    let needles: Vec<&str> = sensitive_values
        .iter()
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .collect();

    // 1) 审计
    let audit_rows = sqlx::query(
        "SELECT audit_id, correlation_id, actor, action, target, at FROM audit_record ORDER BY audit_id",
    )
    .fetch_all(pool)
    .await?;
    for r in audit_rows {
        let blob = format!(
            "{}|{}|{}|{}|{}",
            r.get::<String, _>("correlation_id"),
            r.get::<String, _>("actor"),
            r.get::<String, _>("action"),
            r.get::<String, _>("target"),
            r.get::<String, _>("at"),
        );
        if needles.iter().any(|n| blob.contains(n)) {
            hits.push(format!("audit_record#{}", r.get::<i64, _>("audit_id")));
        }
    }

    // 2) 事件
    let event_rows = sqlx::query(
        "SELECT event_id, occurred_at, correlation_id, payload FROM event_outbox ORDER BY event_id",
    )
    .fetch_all(pool)
    .await?;
    for r in event_rows {
        let blob = format!(
            "{}|{}|{}|{}",
            r.get::<String, _>("event_id"),
            r.get::<String, _>("occurred_at"),
            r.get::<String, _>("correlation_id"),
            r.get::<String, _>("payload"),
        );
        if needles.iter().any(|n| blob.contains(n)) {
            hits.push(format!("event_outbox#{}", r.get::<String, _>("event_id")));
        }
    }

    // 3) 日志
    for (i, line) in logs.iter().enumerate() {
        if needles.iter().any(|n| line.contains(n)) {
            hits.push(format!("log#{i}"));
        }
    }

    let leaks = hits.len();
    Ok(LeakReport { leaks, hits })
}

/// 从记录集合中提取需要扫描的敏感原值（手机号、身份证号、姓名）。
pub fn sensitive_values_of(records: &[Record]) -> Vec<String> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    for rec in records {
        for field in ["mobile", "id_card", "bank_card", "name"] {
            if let Some(v) = rec.text(field) {
                if !v.is_empty() {
                    set.insert(v.to_string());
                }
            }
        }
    }
    set.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Value;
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

    fn meta(status: VersionStatus, class: Classification, org: &str) -> DatasetMeta {
        DatasetMeta {
            dataset_id: "customers".into(),
            status,
            classification: class,
            org_scope: org.into(),
        }
    }

    #[test]
    fn state_machine_allows_only_declared_transitions() {
        use VersionStatus::*;
        assert!(Draft.can_transition(Published));
        assert!(Published.can_transition(Superseded));
        assert!(Published.can_transition(Withdrawn));
        // 其余非法
        assert!(!Draft.can_transition(Superseded));
        assert!(!Draft.can_transition(Withdrawn));
        assert!(!Published.can_transition(Draft));
        assert!(!Published.can_transition(Published));
        assert!(!Superseded.can_transition(Published));
        assert!(!Superseded.can_transition(Withdrawn));
        assert!(!Withdrawn.can_transition(Published));
        assert!(!Withdrawn.can_transition(Superseded));
        assert!(Superseded.is_terminal());
        assert!(Withdrawn.is_terminal());
    }

    #[test]
    fn authorize_checks_published_then_classification_then_org() {
        // 未发布优先于分级
        let scope = AccessScope::new(DataRole::Analyst, "ORG_HQ", Classification::L1Public);
        assert_eq!(
            authorize(
                &scope,
                &meta(VersionStatus::Draft, Classification::L4Restricted, "ORG_HQ")
            ),
            Err(AccessDenied::NotPublished)
        );
        // 分级不足
        let scope = AccessScope::new(DataRole::Analyst, "ORG_HQ", Classification::L2Internal);
        assert_eq!(
            authorize(
                &scope,
                &meta(
                    VersionStatus::Published,
                    Classification::L3Confidential,
                    "ORG_HQ"
                )
            ),
            Err(AccessDenied::ClassificationExceeded)
        );
        // 机构不符
        let scope = AccessScope::new(
            DataRole::Compliance,
            "ORG_BRANCH",
            Classification::L4Restricted,
        );
        assert_eq!(
            authorize(
                &scope,
                &meta(
                    VersionStatus::Published,
                    Classification::L3Confidential,
                    "ORG_HQ"
                )
            ),
            Err(AccessDenied::OrgScopeMismatch)
        );
        // 通过
        let scope = AccessScope::new(DataRole::Compliance, "ORG_HQ", Classification::L4Restricted);
        assert_eq!(
            authorize(
                &scope,
                &meta(
                    VersionStatus::Published,
                    Classification::L3Confidential,
                    "ORG_HQ"
                )
            ),
            Ok(())
        );
    }

    #[test]
    fn only_owner_and_admin_can_publish() {
        assert!(DataRole::DataOwner.can_publish());
        assert!(DataRole::Admin.can_publish());
        assert!(!DataRole::Analyst.can_publish());
        assert!(!DataRole::Compliance.can_publish());
        assert!(!DataRole::DataEngineer.can_publish());
        assert!(!DataRole::Auditor.can_publish());
    }

    #[test]
    fn role_roundtrip() {
        for r in [
            DataRole::Analyst,
            DataRole::Compliance,
            DataRole::DataEngineer,
            DataRole::DataOwner,
            DataRole::Admin,
            DataRole::Auditor,
        ] {
            assert_eq!(DataRole::parse(r.as_str()), Some(r));
        }
        assert_eq!(DataRole::parse("nope"), None);
    }

    #[test]
    fn audit_record_has_no_value_field() {
        let rec = AuditRecord {
            correlation_id: "corr-1".into(),
            actor: "u1".into(),
            action: "read".into(),
            target: "products/v1".into(),
            at: "2026-12-28T00:00:00Z".into(),
        };
        let json = serde_json::to_string(&rec).unwrap();
        assert!(!json.contains("value"));
        assert!(json.contains("correlation_id"));
    }

    #[tokio::test]
    async fn publish_supersedes_previous_version_in_one_transaction() {
        let (_dir, pool) = pool().await;
        // 造一个已发布 v1
        sqlx::query(
            "INSERT INTO dataset_version (dataset_id, version, batch_id, status, record_count, \
             pass_rate, classification, org_scope, published_by) \
             VALUES ('products', 1, 'products/B1', 'published', 1, 1.0, 'L2', 'ORG_HQ', 'u1')",
        )
        .execute(&pool)
        .await
        .unwrap();

        // 造一个可发布批次：clean_record 一条合法 products 记录
        sqlx::query(
            "INSERT INTO ingest_batch (batch_id, source_id, fingerprint, byte_len, record_count, status) \
             VALUES ('products/B2', 'SRC_PRODUCT', 'fp2', 10, 1, 'cleaned')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut rec = Record::new();
        rec.set("id", Value::text("P0001"));
        rec.set("name", Value::text("稳健债券A"));
        rec.set("price", Value::Money(10000));
        rec.set("category", Value::text("fund"));
        sqlx::query(
            "INSERT INTO clean_record (batch_id, line_no, payload) VALUES ('products/B2', 1, ?)",
        )
        .bind(rec.to_json())
        .execute(&pool)
        .await
        .unwrap();

        let out = publish(
            &pool,
            &PublishRequest {
                dataset_id: "products".into(),
                batch_id: "products/B2".into(),
                actor: "u1".into(),
                correlation_id: "corr-1".into(),
                at: "2026-12-28T00:00:00Z".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(out.version, 2);
        assert_eq!(out.superseded, Some(1));

        let versions = list_versions(&pool, "products").await.unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].status, VersionStatus::Superseded);
        assert_eq!(versions[0].superseded_by, Some(2));
        assert_eq!(versions[1].status, VersionStatus::Published);

        // 审计与事件
        let audit = list_audit(&pool, Some("corr-1")).await.unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].action, "publish");
        let events = list_events(&pool).await.unwrap();
        assert_eq!(events.len(), 2);
        assert!(events
            .iter()
            .any(|e| e.payload["type"] == "DatasetPublished"));
        assert!(events
            .iter()
            .any(|e| e.payload["type"] == "DatasetSuperseded"));
    }

    #[tokio::test]
    async fn publish_rejects_when_gate_fails() {
        let (_dir, pool) = pool().await;
        sqlx::query(
            "INSERT INTO ingest_batch (batch_id, source_id, fingerprint, byte_len, record_count, status) \
             VALUES ('products/B1', 'SRC_PRODUCT', 'fp1', 10, 1, 'cleaned')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut rec = Record::new();
        rec.set("id", Value::text("P0001"));
        rec.set("name", Value::text("稳健债券A"));
        rec.set("price", Value::Missing); // Blocker
        rec.set("category", Value::text("fund"));
        sqlx::query(
            "INSERT INTO clean_record (batch_id, line_no, payload) VALUES ('products/B1', 1, ?)",
        )
        .bind(rec.to_json())
        .execute(&pool)
        .await
        .unwrap();
        // 门禁读的是已落库的 quality_issue（不重算）：预置一条 Blocker
        sqlx::query(
            "INSERT INTO quality_issue (batch_id, line_no, rule, field, key, severity, detail) \
             VALUES ('products/B1', 1, 'not_null', 'price', 'P0001', 'blocker', '字段缺失')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let err = publish(
            &pool,
            &PublishRequest {
                dataset_id: "products".into(),
                batch_id: "products/B1".into(),
                actor: "u1".into(),
                correlation_id: "corr-2".into(),
                at: "2026-12-28T00:00:00Z".into(),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PublishError::GateRejected { .. }));
        assert!(list_versions(&pool, "products").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn unauthorized_read_is_denied_and_audited() {
        let (_dir, pool) = pool().await;
        sqlx::query(
            "INSERT INTO dataset_version (dataset_id, version, batch_id, status, record_count, \
             pass_rate, classification, org_scope, published_by) \
             VALUES ('customers', 1, 'customers/B2', 'published', 1, 1.0, 'L3', 'ORG_HQ', 'u1')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut rec = Record::new();
        rec.set("id", Value::text("C0001"));
        rec.set("name", Value::text("张三"));
        rec.set("mobile", Value::text("13800000001"));
        sqlx::query(
            "INSERT INTO dataset_record (dataset_id, version, record_key, payload, \
             origin_source, origin_batch, origin_line) VALUES ('customers', 1, 'C0001', ?, 'SRC_CUSTOMER', 'customers/B2', 1)",
        )
        .bind(rec.to_json())
        .execute(&pool)
        .await
        .unwrap();

        let scope = AccessScope::new(DataRole::Analyst, "ORG_HQ", Classification::L2Internal);
        let err = read_records(
            &pool,
            &scope,
            "customers",
            1,
            "u-analyst",
            "corr-3",
            "2026-12-28T00:00:00Z",
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            PublishError::Denied(AccessDenied::ClassificationExceeded)
        );

        let audit = list_audit(&pool, Some("corr-3")).await.unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].action, "deny");
        assert_eq!(audit[0].target, "customers/v1");
    }

    #[tokio::test]
    async fn authorized_read_returns_masked_values_only() {
        let (_dir, pool) = pool().await;
        sqlx::query(
            "INSERT INTO dataset_version (dataset_id, version, batch_id, status, record_count, \
             pass_rate, classification, org_scope, published_by) \
             VALUES ('customers', 1, 'customers/B2', 'published', 1, 1.0, 'L3', 'ORG_HQ', 'u1')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut rec = Record::new();
        rec.set("id", Value::text("C0001"));
        rec.set("name", Value::text("张三"));
        rec.set("mobile", Value::text("13800000001"));
        sqlx::query(
            "INSERT INTO dataset_record (dataset_id, version, record_key, payload, \
             origin_source, origin_batch, origin_line) VALUES ('customers', 1, 'C0001', ?, 'SRC_CUSTOMER', 'customers/B2', 1)",
        )
        .bind(rec.to_json())
        .execute(&pool)
        .await
        .unwrap();

        let scope = AccessScope::new(DataRole::Compliance, "ORG_HQ", Classification::L4Restricted);
        let rows = read_records(
            &pool,
            &scope,
            "customers",
            1,
            "u-comp",
            "corr-4",
            "2026-12-28T00:00:00Z",
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1.text("mobile"), Some("138****0001"));
        assert_eq!(rows[0].1.text("name"), Some("张*"));

        let audit = list_audit(&pool, Some("corr-4")).await.unwrap();
        assert_eq!(audit[0].action, "read");
    }

    #[tokio::test]
    async fn scan_leaks_reports_zero_for_clean_audit_and_events() {
        let (_dir, pool) = pool().await;
        write_audit(
            &pool,
            &AuditRecord {
                correlation_id: "corr-5".into(),
                actor: "u1".into(),
                action: "publish".into(),
                target: "products/v1".into(),
                at: "2026-12-28T00:00:00Z".into(),
            },
        )
        .await
        .unwrap();
        let report = scan_leaks(&pool, &["13800000001".to_string(), "张三".to_string()], &[])
            .await
            .unwrap();
        assert_eq!(report.leaks, 0);
    }

    #[tokio::test]
    async fn scan_leaks_detects_leak_in_log() {
        let (_dir, pool) = pool().await;
        let report = scan_leaks(
            &pool,
            &["13800000001".to_string()],
            &["debug: mobile=13800000001".to_string()],
        )
        .await
        .unwrap();
        assert_eq!(report.leaks, 1);
        assert_eq!(report.hits, vec!["log#0".to_string()]);
    }

    #[tokio::test]
    async fn partial_unique_index_blocks_second_published_version() {
        let (_dir, pool) = pool().await;
        sqlx::query(
            "INSERT INTO dataset_version (dataset_id, version, batch_id, status, record_count, \
             pass_rate, classification, org_scope, published_by) \
             VALUES ('products', 1, 'products/B1', 'published', 1, 1.0, 'L2', 'ORG_HQ', 'u1')",
        )
        .execute(&pool)
        .await
        .unwrap();
        // 直接插第二个 published：部分唯一索引必须拒绝（INV-04 的结构性保证）
        let err = sqlx::query(
            "INSERT INTO dataset_version (dataset_id, version, batch_id, status, record_count, \
             pass_rate, classification, org_scope, published_by) \
             VALUES ('products', 2, 'products/B2', 'published', 1, 1.0, 'L2', 'ORG_HQ', 'u1')",
        )
        .execute(&pool)
        .await
        .unwrap_err();
        assert!(err.to_string().to_lowercase().contains("unique"));

        // 非 published 状态不受该索引限制
        sqlx::query(
            "INSERT INTO dataset_version (dataset_id, version, batch_id, status, record_count, \
             pass_rate, classification, org_scope, published_by) \
             VALUES ('products', 2, 'products/B2', 'draft', 1, 1.0, 'L2', 'ORG_HQ', 'u1')",
        )
        .execute(&pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn withdraw_moves_published_to_withdrawn_and_emits_event() {
        let (_dir, pool) = pool().await;
        sqlx::query(
            "INSERT INTO dataset_version (dataset_id, version, batch_id, status, record_count, \
             pass_rate, classification, org_scope, published_by) \
             VALUES ('products', 1, 'products/B1', 'published', 1, 1.0, 'L2', 'ORG_HQ', 'u1')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let out = withdraw(
            &pool,
            "products",
            "u-owner",
            "corr-w",
            "2026-12-28T00:00:00Z",
        )
        .await
        .unwrap();
        assert_eq!(out.status, VersionStatus::Withdrawn);
        assert!(current_version(&pool, "products").await.unwrap().is_none());
        let events = list_events(&pool).await.unwrap();
        assert!(events
            .iter()
            .any(|e| e.payload["type"] == "DatasetWithdrawn"));
        // 终态不可再撤回
        let err = withdraw(
            &pool,
            "products",
            "u-owner",
            "corr-w2",
            "2026-12-28T00:00:00Z",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PublishError::DatasetNotFound(_)));
    }
}

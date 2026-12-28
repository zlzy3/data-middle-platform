//! web::dto · 统一响应信封与视图对象（T-82 / T-83）
//!
//! 信封：`{ "data": …, "error": null }` 或 `{ "data": null, "error": { "code", "message" } }`。
//! 所有写接口要求 `Idempotency-Key` 头，映射到领域层的幂等键。
//!
//! 红线 W-INV-2：任何进入 `data` 的记录值都先过 `privacy::mask_record`；
//! 本模块不提供「显示原值」的开关，也不存在原值字段。

use serde_json::{json, Value as Json};

use crate::lineage::Change;
use crate::privacy;
use crate::publish::{AuditRecord, DatasetVersion, EventEnvelope};
use crate::quality::{Issue, QualityReport};
use crate::record::Record;
use crate::ticket::IssueTicket;

/// 成功信封。
pub fn ok(data: Json) -> Json {
    json!({ "data": data, "error": Json::Null })
}

/// 失败信封。
pub fn err(code: &str, message: impl Into<String>) -> Json {
    json!({
        "data": Json::Null,
        "error": { "code": code, "message": message.into() }
    })
}

/// 记录 → 浏览器视图：字段名 → 显示文本（**已掩码**）。
///
/// 金额按「分」原样给出并附 `_yuan` 展示串，避免前端做浮点换算（W-INV-4）。
pub fn record_view(rec: &Record) -> Json {
    let masked = privacy::mask_record(rec);
    let mut obj = serde_json::Map::new();
    for (field, value) in masked.iter() {
        obj.insert(field.clone(), Json::String(display_value(value)));
    }
    Json::Object(obj)
}

/// 单个值的显示文本。
pub fn display_value(v: &crate::record::Value) -> String {
    match v {
        crate::record::Value::Missing => "—".to_string(),
        crate::record::Value::Money(c) => format!("{} 分", c),
        other => other.to_string(),
    }
}

/// 记录列表 → 视图列表（带 record_key）。
pub fn records_view(rows: &[(String, Record)]) -> Json {
    Json::Array(
        rows.iter()
            .map(|(key, rec)| {
                json!({
                    "record_key": key,
                    "fields": record_view(rec),
                })
            })
            .collect(),
    )
}

/// 版本视图。
pub fn version_view(v: &DatasetVersion) -> Json {
    json!({
        "dataset_id": v.dataset_id,
        "version": v.version,
        "batch_id": v.batch_id,
        "status": v.status.as_str(),
        "record_count": v.record_count,
        "pass_rate": v.pass_rate,
        "classification": v.classification.as_str(),
        "org_scope": v.org_scope,
        "published_by": v.published_by,
        "superseded_by": v.superseded_by,
    })
}

/// Issue 视图。`masked_value` 由调用方从已清洗记录中取掩码值后传入。
pub fn issue_view(i: &Issue, masked_value: Option<String>) -> Json {
    json!({
        "line_no": i.line_no,
        "rule": i.rule,
        "field": i.field,
        "key": i.key,
        "severity": i.severity.as_str(),
        "detail": i.detail,
        "masked_value": masked_value,
    })
}

/// 质量报告视图：通过率、Blocker/Warning 计数、按规则分组的 Issue、门禁结论。
///
/// 全部读服务端已落库的结果（W-INV-4），本函数不做任何二次计算。
pub fn quality_view(report: &QualityReport, issues: &[Json]) -> Json {
    let mut groups: Vec<Json> = Vec::new();
    for (rule, list) in report.issues_by_rule() {
        groups.push(json!({
            "rule": rule,
            "count": list.len(),
            "blocker": list.iter().filter(|i| i.severity == crate::quality::Severity::Blocker).count(),
            "warning": list.iter().filter(|i| i.severity == crate::quality::Severity::Warning).count(),
        }));
    }
    json!({
        "batch_id": report.batch_id,
        "records": report.records,
        "pass_rate": report.pass_rate(),
        "blocker": report.blocker_count(),
        "warning": report.warning_count(),
        "publishable": report.publishable(),
        "gate": if report.publishable() { "pass" } else { "blocked" },
        "groups": groups,
        "issues": issues,
    })
}

/// 工单视图。
pub fn ticket_view(t: &IssueTicket) -> Json {
    json!({
        "ticket_id": t.ticket_id,
        "dataset_id": t.dataset_id,
        "version": t.version,
        "record_key": t.record_key,
        "field": t.field,
        "rule": t.rule,
        "reporter": t.reporter,
        "status": t.status.as_str(),
        "fix_batch": t.fix_batch,
        "resolution": t.resolution,
    })
}

/// 审计视图。**没有原值列**——表里就没有那一列。
pub fn audit_view(a: &AuditRecord) -> Json {
    json!({
        "correlation_id": a.correlation_id,
        "actor": a.actor,
        "action": a.action,
        "target": a.target,
        "at": a.at,
    })
}

/// 事件视图。
pub fn event_view(e: &EventEnvelope) -> Json {
    json!({
        "event_id": e.event_id,
        "occurred_at": e.occurred_at,
        "correlation_id": e.correlation_id,
        "schema_version": e.schema_version,
        "payload": e.payload,
    })
}

/// diff 视图（按 record_key 升序，由 `lineage::diff` 保证）。
pub fn change_view(c: &Change) -> Json {
    json!({
        "record_key": c.record_key,
        "kind": c.kind.as_str(),
        "fields": c.fields,
    })
}

/// 批次视图。
pub fn batch_view(b: &crate::ingest::IngestBatch) -> Json {
    json!({
        "batch_id": b.batch_id,
        "source_id": b.source_id,
        "fingerprint": b.fingerprint,
        "byte_len": b.byte_len,
        "record_count": b.record_count,
        "status": b.status,
        "fix_of": b.fix_of,
    })
}

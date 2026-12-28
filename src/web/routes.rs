//! web::routes · 15 个接口 + 登录/登出 + `/admin` 静态资源（T-80 / T-82 / T-83）
//!
//! 接口清单（设计文档 8.3 节）：
//! | 页面 | 接口 | 领域函数 |
//! |---|---|---|
//! | W1 | GET  /api/overview | publish::current_versions + ticket::count_open + event_outbox |
//! | W2 | GET  /api/batches | ingest::list_batches |
//! | W2 | POST /api/batches | ingest::ingest |
//! | W3 | GET  /api/batches/:id/quality | quality_store 落库结果 + QualityReport |
//! | W4 | GET  /api/datasets/:id/versions | publish::list_versions |
//! | W4 | GET  /api/datasets/:id/versions/:v/records | publish::read_records（经 authorize） |
//! | W4 | POST /api/datasets/:id/publish | publish::publish |
//! | W4 | POST /api/datasets/:id/withdraw | publish::withdraw |
//! | W4 | GET  /api/datasets/:id/diff | lineage::diff |
//! | W5 | GET  /api/tickets | ticket::list_tickets |
//! | W5 | POST /api/tickets | ticket::open_ticket |
//! | W5 | POST /api/tickets/:id/resolve | ticket::resolve_ticket |
//! | W5 | POST /api/tickets/:id/close | ticket::close_ticket |
//! | W6 | GET  /api/lineage/impact | lineage::impact |
//! | W7 | GET  /api/audit | audit_record 只读 |
//!
//! 另加 3 个会话接口（T-81）：POST /api/login、POST /api/logout、GET /api/me。

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{json, Value as JsonValue};
use sqlx::{Row, SqlitePool};

use super::auth::{self, CurrentUser};
use super::dto;
use super::AppState;
use crate::clean_store;
use crate::ingest;
use crate::lineage;
use crate::privacy;
use crate::publish::{self, AuditRecord, PublishError, PublishRequest};
use crate::quality::{self, CheckContext};
use crate::quality_store;
use crate::ticket::{self, OpenTicketRequest, TicketError, TicketStatus};

/// 内嵌静态资源（`web/static/`），保持「单二进制」交付形态。
#[derive(RustEmbed)]
#[folder = "web/static/"]
struct Assets;

// ---------------------------------------------------------------------------
// 路由装配
// ---------------------------------------------------------------------------

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/me", get(me))
        .route("/api/overview", get(overview))
        .route("/api/batches", get(list_batches).post(create_batch))
        .route("/api/batches/*rest", get(batch_quality))
        .route("/api/datasets/:id/versions", get(list_versions))
        .route(
            "/api/datasets/:id/versions/:v/records",
            get(version_records),
        )
        .route("/api/datasets/:id/publish", post(publish_dataset))
        .route("/api/datasets/:id/withdraw", post(withdraw_dataset))
        .route("/api/datasets/:id/diff", get(diff_versions))
        .route("/api/tickets", get(list_tickets).post(open_ticket))
        .route("/api/tickets/:id/triage", post(triage_ticket))
        .route("/api/tickets/:id/fixing", post(start_fixing))
        .route("/api/tickets/:id/resolve", post(resolve_ticket))
        .route("/api/tickets/:id/close", post(close_ticket))
        .route("/api/lineage/impact", get(lineage_impact))
        .route("/api/audit", get(list_audit))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state.clone());

    Router::new()
        .merge(api)
        .route("/admin", get(admin_index))
        .route("/admin/*path", get(admin_asset))
        .route("/", get(admin_index))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// 认证中间件（T-81）
// ---------------------------------------------------------------------------

/// 会话中间件：解析 Cookie → 注入 `CurrentUser`；`/api/*`（除 login）未登录返回 401。
async fn auth_middleware(
    State(state): State<AppState>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let token = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| auth::token_from_cookie(Some(c)));

    if let Some(t) = token {
        let now = now_iso();
        if let Ok(Some(user)) = auth::user_by_token(&state.pool, &t, &now).await {
            req.extensions_mut().insert(user);
        }
    }

    let is_public = path == "/api/login";
    if !is_public && path.starts_with("/api/") && req.extensions().get::<CurrentUser>().is_none() {
        return (
            StatusCode::UNAUTHORIZED,
            Json(dto::err("unauthorized", "未登录或会话已过期")),
        )
            .into_response();
    }

    next.run(req).await
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

/// 入口层时点（领域层禁止 now()，时点由调用方注入）。
fn now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn json_resp(status: StatusCode, body: JsonValue) -> Response {
    (status, Json(body)).into_response()
}

fn ok_resp(data: JsonValue) -> Response {
    json_resp(StatusCode::OK, dto::ok(data))
}

fn fail(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_resp(status, dto::err(code, message))
}

/// 取 `Idempotency-Key` 头。
fn idem_key(headers: &HeaderMap) -> Option<String> {
    headers
        .get("Idempotency-Key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 幂等键命中则回放首次响应（W-INV-3）。
async fn idem_lookup(pool: &SqlitePool, key: &str) -> Option<Response> {
    let row = sqlx::query("SELECT status, body FROM idempotency_key WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
        .ok()??;
    let status: i64 = row.get("status");
    let body: String = row.get("body");
    let parsed: JsonValue = serde_json::from_str(&body).unwrap_or(JsonValue::Null);
    Some(json_resp(
        StatusCode::from_u16(status as u16).unwrap_or(StatusCode::OK),
        parsed,
    ))
}

/// 记录首次响应（幂等键）。
async fn idem_store(
    pool: &SqlitePool,
    key: &str,
    method: &str,
    path: &str,
    status: u16,
    body: &JsonValue,
) {
    let _ = sqlx::query(
        "INSERT OR IGNORE INTO idempotency_key (key, method, path, status, body, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(key)
    .bind(method)
    .bind(path)
    .bind(status as i64)
    .bind(body.to_string())
    .bind(now_iso())
    .execute(pool)
    .await;
}

/// 写一条 `deny` 审计（W-INV-1：越权一律 403 并写 deny 审计）。
async fn deny_audit(pool: &SqlitePool, user: &CurrentUser, target: &str, correlation_id: &str) {
    let _ = publish::write_audit(
        pool,
        &AuditRecord {
            correlation_id: correlation_id.to_string(),
            actor: user.username.clone(),
            action: "deny".to_string(),
            target: target.to_string(),
            at: now_iso(),
        },
    )
    .await;
}

// ---------------------------------------------------------------------------
// 会话接口（T-81）
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct LoginBody {
    username: String,
    password: String,
}

async fn login(State(state): State<AppState>, Json(body): Json<LoginBody>) -> Response {
    let found = match auth::find_user_by_username(&state.pool, &body.username).await {
        Ok(f) => f,
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    };
    let Some((user, hash)) = found else {
        return fail(
            StatusCode::UNAUTHORIZED,
            "bad_credentials",
            "用户名或口令不正确",
        );
    };
    if !auth::verify_password(&hash, &body.password) {
        return fail(
            StatusCode::UNAUTHORIZED,
            "bad_credentials",
            "用户名或口令不正确",
        );
    }

    let at = now_iso();
    let token = auth::new_token(&user.user_id, &at, &body.username);
    let expires = (chrono::Utc::now() + chrono::Duration::hours(8))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    if let Err(e) = auth::create_session(&state.pool, &token, &user.user_id, &expires).await {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string());
    }

    let mut resp = ok_resp(json!({
        "user_id": user.user_id,
        "username": user.username,
        "role": user.role.as_str(),
        "org_scope": user.org_scope,
        "max_level": user.max_level.as_str(),
        "can_publish": user.can_publish(),
        "can_ingest": user.can_ingest(),
        "can_audit": user.can_audit(),
    }));
    if let Ok(v) = header::HeaderValue::from_str(&auth::session_cookie(&token, 8 * 3600)) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(t) = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| auth::token_from_cookie(Some(c)))
    {
        let _ = auth::delete_session(&state.pool, &t).await;
    }
    let mut resp = ok_resp(json!({ "logged_out": true }));
    if let Ok(v) = header::HeaderValue::from_str(&auth::clear_cookie()) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

async fn me(user: CurrentUser) -> Response {
    ok_resp(json!({
        "user_id": user.user_id,
        "username": user.username,
        "role": user.role.as_str(),
        "org_scope": user.org_scope,
        "max_level": user.max_level.as_str(),
        "can_publish": user.can_publish(),
        "can_ingest": user.can_ingest(),
        "can_audit": user.can_audit(),
    }))
}

// ---------------------------------------------------------------------------
// W1 · 总览
// ---------------------------------------------------------------------------

/// GET /api/overview —— 一次聚合，避免首屏 3 次请求。
async fn overview(State(state): State<AppState>, user: CurrentUser) -> Response {
    let pool = &state.pool;

    let versions = match publish::current_versions(pool).await {
        Ok(v) => v,
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    };
    let open_tickets = ticket::count_open(pool).await.unwrap_or(0);
    let events = publish::list_events(pool).await.unwrap_or_default();

    // 发布时间取自审计（dataset_version 无 published_at 列，不新增列）
    let mut cards = Vec::new();
    for v in &versions {
        let target = format!("{}/v{}", v.dataset_id, v.version);
        let at: Option<String> = sqlx::query(
            "SELECT at FROM audit_record WHERE action = 'publish' AND target = ? \
             ORDER BY audit_id DESC LIMIT 1",
        )
        .bind(&target)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .map(|r| r.get("at"));

        cards.push(json!({
            "dataset_id": v.dataset_id,
            "version": v.version,
            "batch_id": v.batch_id,
            "record_count": v.record_count,
            "pass_rate": v.pass_rate,
            "classification": v.classification.as_str(),
            "org_scope": v.org_scope,
            "published_by": v.published_by,
            "published_at": at,
        }));
    }

    let recent: Vec<JsonValue> = events.iter().rev().take(10).map(dto::event_view).collect();

    ok_resp(json!({
        "datasets": cards,
        "open_tickets": open_tickets,
        "events": recent,
        "role": user.role.as_str(),
        "org_scope": user.org_scope,
    }))
}

// ---------------------------------------------------------------------------
// W2 · 批次接入
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct BatchQuery {
    source_id: Option<String>,
    status: Option<String>,
}

/// GET /api/batches?source_id=&status= —— 按 batch_id 倒序。
async fn list_batches(State(state): State<AppState>, Query(q): Query<BatchQuery>) -> Response {
    let mut rows = match ingest::list_batches(&state.pool).await {
        Ok(r) => r,
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    };
    if let Some(s) = q.source_id.as_deref().filter(|s| !s.is_empty()) {
        rows.retain(|b| b.source_id == s);
    }
    if let Some(s) = q.status.as_deref().filter(|s| !s.is_empty()) {
        rows.retain(|b| b.status == s);
    }
    rows.reverse(); // batch_id 倒序
    let data: Vec<JsonValue> = rows.iter().map(dto::batch_view).collect();
    ok_resp(json!({ "batches": data, "total": data.len() }))
}

#[derive(Deserialize)]
struct CreateBatchBody {
    batch_id: String,
    source_id: String,
    raw: String,
    fix_of: Option<String>,
}

/// POST /api/batches —— 上传 JSONL/CSV 并触发接入（接入 → 清洗 → 质检）。
///
/// `Duplicate` 以 200 + 提示呈现，不是错误（8.3 节）。
async fn create_batch(
    State(state): State<AppState>,
    user: CurrentUser,
    headers: HeaderMap,
    Json(body): Json<CreateBatchBody>,
) -> Response {
    if !user.can_ingest() {
        deny_audit(&state.pool, &user, &body.batch_id, "corr-deny-ingest").await;
        return fail(StatusCode::FORBIDDEN, "forbidden", "当前角色无权接入批次");
    }
    let key = idem_key(&headers);
    if let Some(k) = key.as_deref() {
        if let Some(r) = idem_lookup(&state.pool, k).await {
            return r;
        }
    }

    let outcome = match ingest::ingest(
        &state.pool,
        &body.batch_id,
        &body.source_id,
        &body.raw,
        body.fix_of.as_deref(),
    )
    .await
    {
        Ok(o) => o,
        Err(ingest::IngestError::Empty) => {
            return fail(
                StatusCode::BAD_REQUEST,
                "empty_batch",
                "空批次：没有可接入的记录",
            )
        }
        Err(ingest::IngestError::UnknownSource(s)) => {
            return fail(
                StatusCode::BAD_REQUEST,
                "unknown_source",
                format!("未知数据源: {s}"),
            )
        }
        Err(ingest::IngestError::Parse { line_no, detail }) => {
            return fail(
                StatusCode::BAD_REQUEST,
                "parse_error",
                format!("第 {line_no} 行解析失败: {detail}"),
            )
        }
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    };

    let duplicate = outcome.is_duplicate();
    let batch = outcome.batch().clone();

    // 新批次：清洗 + 质检落库（process_batch 主流程，6.1 节）
    if !duplicate {
        if let Err(e) =
            clean_store::clean_batch(&state.pool, &batch.batch_id, &default_plan()).await
        {
            return fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string());
        }
        let recs = clean_store::clean_records(&state.pool, &batch.batch_id)
            .await
            .unwrap_or_default();
        let dataset = ingest::find_source(&batch.source_id)
            .map(|s| s.dataset_id)
            .unwrap_or("products");
        let issues = quality::check(
            &recs,
            &quality::rules_for(dataset),
            &CheckContext::new("id"),
        );
        if let Err(e) = quality_store::save_issues(&state.pool, &batch.batch_id, &issues).await {
            return fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string());
        }
    }

    let payload = dto::ok(json!({
        "batch": dto::batch_view(&batch),
        "outcome": if duplicate { "duplicate" } else { "created" },
        "message": if duplicate { "已存在，未写入" } else { "已接入" },
    }));
    if let Some(k) = key.as_deref() {
        idem_store(&state.pool, k, "POST", "/api/batches", 200, &payload).await;
    }
    json_resp(StatusCode::OK, payload)
}

/// 默认清洗计划（与 `closed_loop` 一致，固定常量，不在运行时生成）。
fn default_plan() -> crate::clean::CleanPlan {
    use crate::clean::{
        CleanPlan, DigitsOnly, EmptyToMissing, MapEnum, MoneyToCents, NormalizeDate, TrimText,
    };
    CleanPlan::new()
        .on("name", TrimText)
        .on("name", EmptyToMissing)
        .on("price", MoneyToCents)
        .on("mobile", DigitsOnly)
        .on("gender", MapEnum::new([("M", "male"), ("F", "female")]))
        .on("birth_date", NormalizeDate)
}

// ---------------------------------------------------------------------------
// W3 · 质量报告
// ---------------------------------------------------------------------------

/// GET /api/batches/:id/quality —— 读 `quality_issue` 落库结果，不重算。
///
/// 批次号含 `/`（如 `products/B1`），故用通配路由：`/api/batches/*rest`，
/// `rest` 形如 `products/B1/quality`。
async fn batch_quality(State(state): State<AppState>, Path(rest): Path<String>) -> Response {
    let Some(batch_id) = rest.strip_suffix("/quality") else {
        return fail(StatusCode::NOT_FOUND, "not_found", "未知路径");
    };
    let batch_id = batch_id.to_string();

    let batch = match ingest::get_batch(&state.pool, &batch_id).await {
        Ok(Some(b)) => b,
        Ok(None) => return fail(StatusCode::NOT_FOUND, "batch_not_found", "批次不存在"),
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    };

    let recs = clean_store::clean_records(&state.pool, &batch_id)
        .await
        .unwrap_or_default();
    let report = match quality_store::build_report(&state.pool, &batch_id, recs.len()).await {
        Ok(r) => r,
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    };

    // 掩码值：从已清洗记录取该行该字段，过 privacy::mask（W-INV-2）
    let mut issues: Vec<JsonValue> = Vec::new();
    for i in &report.issues {
        let masked = recs
            .iter()
            .find(|(line, _)| *line == i.line_no)
            .map(|(_, rec)| {
                let m = privacy::mask_record(rec);
                dto::display_value(m.get(&i.field))
            });
        issues.push(dto::issue_view(i, masked));
    }

    ok_resp(json!({
        "batch": dto::batch_view(&batch),
        "report": dto::quality_view(&report, &issues),
    }))
}

// ---------------------------------------------------------------------------
// W4 · 数据集与版本
// ---------------------------------------------------------------------------

/// GET /api/datasets/:id/versions —— 含 `superseded_by` 链。
async fn list_versions(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match publish::list_versions(&state.pool, &id).await {
        Ok(v) => {
            let data: Vec<JsonValue> = v.iter().map(dto::version_view).collect();
            ok_resp(json!({ "dataset_id": id, "versions": data }))
        }
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    }
}

/// GET /api/datasets/:id/versions/:v/records —— 经 `authorize`；越权 403 且写 deny 审计。
async fn version_records(
    State(state): State<AppState>,
    user: CurrentUser,
    Path((id, v)): Path<(String, i64)>,
) -> Response {
    let corr = format!("corr-read-{id}-v{v}");
    match publish::read_records(
        &state.pool,
        &user.scope(),
        &id,
        v,
        &user.username,
        &corr,
        &now_iso(),
    )
    .await
    {
        Ok(rows) => ok_resp(json!({
            "dataset_id": id,
            "version": v,
            "records": dto::records_view(&rows),
            "total": rows.len(),
        })),
        Err(PublishError::Denied(d)) => fail(StatusCode::FORBIDDEN, d.reason(), d.to_string()),
        Err(PublishError::VersionNotFound { .. }) => {
            fail(StatusCode::NOT_FOUND, "version_not_found", "版本不存在")
        }
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    }
}

#[derive(Deserialize)]
struct PublishBody {
    batch_id: String,
}

/// POST /api/datasets/:id/publish —— 门禁不过返回 409 + Blocker 摘要。
async fn publish_dataset(
    State(state): State<AppState>,
    user: CurrentUser,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<PublishBody>,
) -> Response {
    if !user.can_publish() {
        deny_audit(
            &state.pool,
            &user,
            &format!("{id}/publish"),
            "corr-deny-publish",
        )
        .await;
        return fail(StatusCode::FORBIDDEN, "forbidden", "当前角色无权发布");
    }
    let key = idem_key(&headers);
    if let Some(k) = key.as_deref() {
        if let Some(r) = idem_lookup(&state.pool, k).await {
            return r;
        }
    }

    // 机构范围：源登记与用户范围必须一致（W-INV-1 服务端判定）
    if let Ok(Some(batch)) = ingest::get_batch(&state.pool, &body.batch_id).await {
        if let Some(spec) = ingest::find_source(&batch.source_id) {
            if spec.org_scope != user.org_scope {
                deny_audit(
                    &state.pool,
                    &user,
                    &format!("{id}/publish"),
                    "corr-deny-org",
                )
                .await;
                return fail(
                    StatusCode::FORBIDDEN,
                    "org_scope_mismatch",
                    "机构范围不匹配",
                );
            }
        }
    }

    let req = PublishRequest {
        dataset_id: id.clone(),
        batch_id: body.batch_id.clone(),
        actor: user.username.clone(),
        correlation_id: format!("corr-publish-{id}"),
        at: now_iso(),
    };

    match publish::publish(&state.pool, &req).await {
        Ok(out) => {
            let payload = dto::ok(json!({
                "dataset_id": out.dataset_id,
                "version": out.version,
                "superseded": out.superseded,
                "record_count": out.record_count,
                "pass_rate": out.pass_rate,
            }));
            if let Some(k) = key.as_deref() {
                idem_store(
                    &state.pool,
                    k,
                    "POST",
                    &format!("/api/datasets/{id}/publish"),
                    200,
                    &payload,
                )
                .await;
            }
            json_resp(StatusCode::OK, payload)
        }
        Err(PublishError::GateRejected { blockers }) => {
            // 409 + Blocker 摘要
            let summary = quality_store::build_report(&state.pool, &body.batch_id, 0)
                .await
                .map(|r| {
                    r.issues
                        .iter()
                        .filter(|i| i.severity == quality::Severity::Blocker)
                        .take(5)
                        .map(|i| {
                            json!({
                                "line_no": i.line_no,
                                "field": i.field,
                                "rule": i.rule,
                                "detail": i.detail,
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            json_resp(
                StatusCode::CONFLICT,
                json!({
                    "data": null,
                    "error": {
                        "code": "gate_rejected",
                        "message": format!("门禁未通过：{blockers} 个 Blocker"),
                        "blockers": blockers,
                        "summary": summary,
                    }
                }),
            )
        }
        Err(PublishError::Denied(d)) => fail(StatusCode::FORBIDDEN, d.reason(), d.to_string()),
        Err(PublishError::OrgScopeConflict { expected, found }) => fail(
            StatusCode::CONFLICT,
            "org_scope_conflict",
            format!("机构范围冲突：期望 {expected}，发现 {found}"),
        ),
        Err(PublishError::ConcurrentPublish) => {
            fail(StatusCode::CONFLICT, "concurrent_publish", "并发发布冲突")
        }
        Err(PublishError::BatchNotFound(b)) => fail(
            StatusCode::NOT_FOUND,
            "batch_not_found",
            format!("批次不存在: {b}"),
        ),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    }
}

/// POST /api/datasets/:id/withdraw —— 写 `DatasetWithdrawn` 事件。
async fn withdraw_dataset(
    State(state): State<AppState>,
    user: CurrentUser,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !user.can_publish() {
        deny_audit(
            &state.pool,
            &user,
            &format!("{id}/withdraw"),
            "corr-deny-withdraw",
        )
        .await;
        return fail(StatusCode::FORBIDDEN, "forbidden", "当前角色无权撤回");
    }
    let key = idem_key(&headers);
    if let Some(k) = key.as_deref() {
        if let Some(r) = idem_lookup(&state.pool, k).await {
            return r;
        }
    }

    match publish::withdraw(
        &state.pool,
        &id,
        &user.username,
        &format!("corr-withdraw-{id}"),
        &now_iso(),
    )
    .await
    {
        Ok(v) => {
            let payload = dto::ok(json!({ "version": dto::version_view(&v) }));
            if let Some(k) = key.as_deref() {
                idem_store(
                    &state.pool,
                    k,
                    "POST",
                    &format!("/api/datasets/{id}/withdraw"),
                    200,
                    &payload,
                )
                .await;
            }
            json_resp(StatusCode::OK, payload)
        }
        Err(PublishError::DatasetNotFound(_)) => fail(
            StatusCode::NOT_FOUND,
            "dataset_not_found",
            "数据集无现行版本",
        ),
        Err(PublishError::IllegalTransition { from, to }) => fail(
            StatusCode::CONFLICT,
            "illegal_transition",
            format!("非法状态迁移: {from} → {to}"),
        ),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    }
}

#[derive(Deserialize)]
struct DiffQuery {
    from: i64,
    to: i64,
}

/// GET /api/datasets/:id/diff?from=&to= —— 双指针归并结果，按 record_key 排序。
async fn diff_versions(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<DiffQuery>,
) -> Response {
    match publish::diff_versions(&state.pool, &id, q.from, q.to).await {
        Ok(changes) => {
            let data: Vec<JsonValue> = changes.iter().map(dto::change_view).collect();
            ok_resp(json!({
                "dataset_id": id,
                "from": q.from,
                "to": q.to,
                "changes": data,
                "total": data.len(),
            }))
        }
        Err(PublishError::VersionNotFound { .. }) => {
            fail(StatusCode::NOT_FOUND, "version_not_found", "版本不存在")
        }
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    }
}

// ---------------------------------------------------------------------------
// W5 · 质量工单
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct TicketQuery {
    status: Option<String>,
    dataset_id: Option<String>,
}

/// GET /api/tickets?status=&dataset_id=
async fn list_tickets(State(state): State<AppState>, Query(q): Query<TicketQuery>) -> Response {
    let status = q.status.as_deref().and_then(TicketStatus::parse);
    match ticket::list_tickets(&state.pool, status, q.dataset_id.as_deref()).await {
        Ok(list) => {
            let data: Vec<JsonValue> = list.iter().map(dto::ticket_view).collect();
            ok_resp(json!({ "tickets": data, "total": data.len() }))
        }
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    }
}

#[derive(Deserialize)]
struct OpenTicketBody {
    dataset_id: String,
    version: i64,
    record_key: String,
    field: String,
    rule: String,
}

/// POST /api/tickets —— 重复开单返回既有 ticket_id（INV-09）。
async fn open_ticket(
    State(state): State<AppState>,
    user: CurrentUser,
    headers: HeaderMap,
    Json(body): Json<OpenTicketBody>,
) -> Response {
    let key = idem_key(&headers);
    if let Some(k) = key.as_deref() {
        if let Some(r) = idem_lookup(&state.pool, k).await {
            return r;
        }
    }

    let req = OpenTicketRequest {
        dataset_id: body.dataset_id.clone(),
        version: body.version,
        record_key: body.record_key.clone(),
        field: body.field.clone(),
        rule: body.rule.clone(),
        reporter: user.username.clone(),
        correlation_id: format!("corr-{}-{}", body.dataset_id, body.record_key),
        at: now_iso(),
    };

    match ticket::open_ticket(&state.pool, &req).await {
        Ok(out) => {
            let payload = dto::ok(json!({
                "ticket": dto::ticket_view(&out.ticket),
                "created": out.created,
                "ticket_id": out.ticket.ticket_id,
            }));
            if let Some(k) = key.as_deref() {
                idem_store(&state.pool, k, "POST", "/api/tickets", 200, &payload).await;
            }
            json_resp(StatusCode::OK, payload)
        }
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    }
}

/// POST /api/tickets/:id/triage —— 分派（`Open → Triaged`）。
///
/// 设计文档 8.3 的 15 个接口未列此动作，但工单状态机要求
/// `Open→Triaged→Fixing→Resubmitted→Closed`，否则 resolve 永远不可达。
/// 本接口只驱动既有 `ticket::triage_ticket`，不新增业务规则。
async fn triage_ticket(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Response {
    if !user.can_handle_ticket() {
        deny_audit(&state.pool, &user, &id, "corr-deny-triage").await;
        return fail(StatusCode::FORBIDDEN, "forbidden", "当前角色无权处理工单");
    }
    match ticket::triage_ticket(
        &state.pool,
        &id,
        &user.username,
        &format!("corr-{id}"),
        &now_iso(),
    )
    .await
    {
        Ok(t) => ok_resp(json!({ "ticket": dto::ticket_view(&t) })),
        Err(TicketError::NotFound(_)) => {
            fail(StatusCode::NOT_FOUND, "ticket_not_found", "工单不存在")
        }
        Err(TicketError::IllegalTransition { from, to }) => fail(
            StatusCode::CONFLICT,
            "illegal_transition",
            format!("非法状态迁移: {from} → {to}"),
        ),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    }
}

/// POST /api/tickets/:id/fixing —— 开始修复（`Triaged → Fixing`）。
async fn start_fixing(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Response {
    if !user.can_handle_ticket() {
        deny_audit(&state.pool, &user, &id, "corr-deny-fixing").await;
        return fail(StatusCode::FORBIDDEN, "forbidden", "当前角色无权处理工单");
    }
    match ticket::start_fixing(
        &state.pool,
        &id,
        &user.username,
        &format!("corr-{id}"),
        &now_iso(),
    )
    .await
    {
        Ok(t) => ok_resp(json!({ "ticket": dto::ticket_view(&t) })),
        Err(TicketError::NotFound(_)) => {
            fail(StatusCode::NOT_FOUND, "ticket_not_found", "工单不存在")
        }
        Err(TicketError::IllegalTransition { from, to }) => fail(
            StatusCode::CONFLICT,
            "illegal_transition",
            format!("非法状态迁移: {from} → {to}"),
        ),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    }
}

#[derive(Deserialize)]
struct ResolveBody {
    fix_batch: String,
}

/// POST /api/tickets/:id/resolve —— 需带 `fix_batch`。
async fn resolve_ticket(
    State(state): State<AppState>,
    user: CurrentUser,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ResolveBody>,
) -> Response {
    if !user.can_handle_ticket() {
        deny_audit(&state.pool, &user, &id, "corr-deny-resolve").await;
        return fail(StatusCode::FORBIDDEN, "forbidden", "当前角色无权处理工单");
    }
    let key = idem_key(&headers);
    if let Some(k) = key.as_deref() {
        if let Some(r) = idem_lookup(&state.pool, k).await {
            return r;
        }
    }

    match ticket::resolve_ticket(
        &state.pool,
        &id,
        &body.fix_batch,
        &user.username,
        &format!("corr-{id}"),
        &now_iso(),
    )
    .await
    {
        Ok(t) => {
            let payload = dto::ok(json!({ "ticket": dto::ticket_view(&t) }));
            if let Some(k) = key.as_deref() {
                idem_store(
                    &state.pool,
                    k,
                    "POST",
                    &format!("/api/tickets/{id}/resolve"),
                    200,
                    &payload,
                )
                .await;
            }
            json_resp(StatusCode::OK, payload)
        }
        Err(TicketError::NotFound(_)) => {
            fail(StatusCode::NOT_FOUND, "ticket_not_found", "工单不存在")
        }
        Err(TicketError::MissingFixBatch) => {
            fail(StatusCode::BAD_REQUEST, "missing_fix_batch", "缺少修复批次")
        }
        Err(TicketError::FixBatchNotPublished(b)) => fail(
            StatusCode::CONFLICT,
            "fix_batch_not_published",
            format!("修复批次未发布: {b}"),
        ),
        Err(TicketError::IllegalTransition { from, to }) => fail(
            StatusCode::CONFLICT,
            "illegal_transition",
            format!("非法状态迁移: {from} → {to}"),
        ),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    }
}

#[derive(Deserialize)]
struct CloseBody {
    resolution: String,
}

/// POST /api/tickets/:id/close —— 校验修复批次已发布。
async fn close_ticket(
    State(state): State<AppState>,
    user: CurrentUser,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<CloseBody>,
) -> Response {
    if !user.can_handle_ticket() {
        deny_audit(&state.pool, &user, &id, "corr-deny-close").await;
        return fail(StatusCode::FORBIDDEN, "forbidden", "当前角色无权关闭工单");
    }
    let key = idem_key(&headers);
    if let Some(k) = key.as_deref() {
        if let Some(r) = idem_lookup(&state.pool, k).await {
            return r;
        }
    }

    match ticket::close_ticket(
        &state.pool,
        &id,
        &body.resolution,
        &user.username,
        &format!("corr-{id}"),
        &now_iso(),
    )
    .await
    {
        Ok(t) => {
            let payload = dto::ok(json!({ "ticket": dto::ticket_view(&t) }));
            if let Some(k) = key.as_deref() {
                idem_store(
                    &state.pool,
                    k,
                    "POST",
                    &format!("/api/tickets/{id}/close"),
                    200,
                    &payload,
                )
                .await;
            }
            json_resp(StatusCode::OK, payload)
        }
        Err(TicketError::NotFound(_)) => {
            fail(StatusCode::NOT_FOUND, "ticket_not_found", "工单不存在")
        }
        Err(TicketError::MissingResolution) => fail(
            StatusCode::BAD_REQUEST,
            "missing_resolution",
            "缺少验收结论",
        ),
        Err(TicketError::FixBatchNotPublished(b)) => fail(
            StatusCode::CONFLICT,
            "fix_batch_not_published",
            format!("修复批次未发布: {b}"),
        ),
        Err(TicketError::IllegalTransition { from, to }) => fail(
            StatusCode::CONFLICT,
            "illegal_transition",
            format!("非法状态迁移: {from} → {to}"),
        ),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    }
}

// ---------------------------------------------------------------------------
// W6 · 血缘与影响分析
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ImpactQuery {
    node: String,
    include_refs: Option<bool>,
}

/// GET /api/lineage/impact?node= —— 返回可达闭包，节点按名称排序。
async fn lineage_impact(State(state): State<AppState>, Query(q): Query<ImpactQuery>) -> Response {
    let mut graph = lineage::seed_graph();

    // 合并落库的 lineage_edge（若存在）
    if let Ok(rows) = sqlx::query("SELECT from_node, to_node, kind FROM lineage_edge")
        .fetch_all(&state.pool)
        .await
    {
        for r in rows {
            let from: String = r.get("from_node");
            let to: String = r.get("to_node");
            let kind: String = r.get("kind");
            if kind == "reference" {
                graph.add_reference(from, to);
            } else {
                graph.add_edge(from, to);
            }
        }
    }

    let include_refs = q.include_refs.unwrap_or(true);
    let impacted = graph.impact(&q.node, include_refs);
    let nodes = graph.impact_nodes(&q.node, include_refs);

    let edges: Vec<JsonValue> = graph
        .edges()
        .map(|(f, t)| json!({ "from": f, "to": t, "kind": "derive" }))
        .chain(
            graph
                .references()
                .map(|(f, t)| json!({ "from": f, "to": t, "kind": "reference" })),
        )
        .collect();

    ok_resp(json!({
        "node": q.node,
        "include_refs": include_refs,
        "impacted": impacted,
        "impacted_nodes": nodes,
        "edges": edges,
    }))
}

// ---------------------------------------------------------------------------
// W7 · 审计日志
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct AuditQuery {
    correlation_id: Option<String>,
    actor: Option<String>,
    action: Option<String>,
}

/// GET /api/audit?correlation_id=&actor=&action= —— 只读 `audit_record` 既有列。
async fn list_audit(
    State(state): State<AppState>,
    user: CurrentUser,
    Query(q): Query<AuditQuery>,
) -> Response {
    if !user.can_audit() {
        deny_audit(&state.pool, &user, "audit", "corr-deny-audit").await;
        return fail(
            StatusCode::FORBIDDEN,
            "forbidden",
            "当前角色无权查看审计日志",
        );
    }

    let rows = sqlx::query(
        "SELECT correlation_id, actor, action, target, at FROM audit_record \
         WHERE (?1 IS NULL OR correlation_id = ?1) \
           AND (?2 IS NULL OR actor = ?2) \
           AND (?3 IS NULL OR action = ?3) \
         ORDER BY audit_id",
    )
    .bind(q.correlation_id.as_deref().filter(|s| !s.is_empty()))
    .bind(q.actor.as_deref().filter(|s| !s.is_empty()))
    .bind(q.action.as_deref().filter(|s| !s.is_empty()))
    .fetch_all(&state.pool)
    .await;

    match rows {
        Ok(rows) => {
            let data: Vec<JsonValue> = rows
                .iter()
                .map(|r| {
                    dto::audit_view(&AuditRecord {
                        correlation_id: r.get("correlation_id"),
                        actor: r.get("actor"),
                        action: r.get("action"),
                        target: r.get("target"),
                        at: r.get("at"),
                    })
                })
                .collect();
            ok_resp(json!({ "records": data, "total": data.len() }))
        }
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()),
    }
}

// ---------------------------------------------------------------------------
// /admin 静态资源
// ---------------------------------------------------------------------------

async fn admin_index() -> Response {
    serve_asset("index.html")
}

async fn admin_asset(Path(path): Path<String>) -> Response {
    serve_asset(&path)
}

fn serve_asset(path: &str) -> Response {
    match Assets::get(path) {
        Some(content) => {
            let mime = mime_for(path);
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, mime)],
                content.data.into_owned(),
            )
                .into_response()
        }
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

fn mime_for(path: &str) -> &'static str {
    if path.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if path.ends_with(".js") {
        "application/javascript; charset=utf-8"
    } else if path.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else {
        "application/octet-stream"
    }
}

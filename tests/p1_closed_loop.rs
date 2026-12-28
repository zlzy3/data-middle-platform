//! P1 集成测试（T-70）· 设计文档 v1.1 第 10.2 节「八个集成测试与验收项对应」
//!
//! 每个用例在文件头标注它验证的不变量编号（INV-01—INV-12）或验收项。
//! 全部使用独立临时库 + 固定注入时点，不依赖 now()，可重复运行。
//!
//! 八个用例与验收项一一对应：
//! 1. dirty_batches_report_exactly            → 验收项「固定验收集可重复处理，结果确定」
//! 2. repeated_run_is_deterministic           → 验收项「两次独立运行逐字相同」
//! 3. closed_loop_publishes_v2_and_closes_ticket → 验收项「发现错误→工单→修复→重发」
//! 4. only_one_published_version_exists       → INV-04
//! 5. unauthorized_access_is_denied_and_audited → INV-08
//! 6. no_sensitive_value_leaks_anywhere       → INV-07
//! 7. duplicate_batch_is_idempotent           → INV-01
//! 8. duplicate_ticket_returns_existing_id    → INV-09

use p1::clean::{
    CleanPlan, DigitsOnly, EmptyToMissing, MapEnum, MoneyToCents, NormalizeDate, TrimText,
};
use p1::clean_store;
use p1::ingest::{self, IngestOutcome};
use p1::privacy::{self, Classification, MaskKind};
use p1::publish::{self, AccessScope, DataRole, PublishError, PublishRequest};
use p1::quality::{self, CheckContext, Severity};
use p1::quality_store;
use p1::ticket;
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;

const MIGRATION: &str = include_str!("../migrations/001_init.sql");

/// 固定注入时点（领域层不调用 now()）。
const AT: &str = "2026-12-28T00:00:00Z";
const CORR: &str = "corr-TK-0001";

const PRODUCTS_B1: &str = include_str!("../fixtures/products_B1.jsonl");
const PRODUCTS_B2: &str = include_str!("../fixtures/products_B2.jsonl");
const PRODUCTS_B3: &str = include_str!("../fixtures/products_B3.jsonl");
const CUSTOMERS_B1: &str = include_str!("../fixtures/customers_B1.jsonl");
const CUSTOMERS_B2: &str = include_str!("../fixtures/customers_B2.jsonl");
const TRANSACTIONS_B1: &str = include_str!("../fixtures/transactions_B1.csv");

/// 固定清洗规则链（与 closed_loop.rs / main.rs 的 demo_plan 一致）。
fn plan() -> CleanPlan {
    CleanPlan::new()
        .on("name", TrimText)
        .on("name", EmptyToMissing)
        .on("price", MoneyToCents)
        .on("amount", MoneyToCents)
        .on("fee", MoneyToCents)
        .on("mobile", DigitsOnly)
        .on("gender", MapEnum::new([("M", "male"), ("F", "female")]))
        .on("birth_date", NormalizeDate)
}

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

fn dataset_of(source: &str) -> &'static str {
    match source {
        "SRC_PRODUCT" => "products",
        "SRC_CUSTOMER" => "customers",
        "SRC_TRANSACTION" => "transactions",
        other => panic!("未知数据源 {other}"),
    }
}

fn key_field_of(dataset: &str) -> &'static str {
    match dataset {
        "transactions" => "txn_id",
        _ => "id",
    }
}

/// 接入 → 清洗 → 质检 → 落库，返回 (记录数, 报告)。
async fn process(
    pool: &SqlitePool,
    batch: &str,
    source: &str,
    raw: &str,
    fix_of: Option<&str>,
) -> (usize, quality::QualityReport) {
    ingest::ingest(pool, batch, source, raw, fix_of)
        .await
        .unwrap();
    clean_store::clean_batch(pool, batch, &plan())
        .await
        .unwrap();
    let recs = clean_store::clean_records(pool, batch).await.unwrap();
    let dataset = dataset_of(source);
    let issues = quality::check(
        &recs,
        &quality::rules_for(dataset),
        &CheckContext::new(key_field_of(dataset)),
    );
    quality_store::save_issues(pool, batch, &issues)
        .await
        .unwrap();
    let report = quality_store::build_report(pool, batch, recs.len())
        .await
        .unwrap();
    (recs.len(), report)
}

fn report_line(batch: &str, report: &quality::QualityReport) -> String {
    format!(
        "p1 batch={} records={} pass_rate={:.2} blocker={} warning={} decision={}",
        batch,
        report.records,
        report.pass_rate(),
        report.blocker_count(),
        report.warning_count(),
        if report.publishable() {
            "publishable"
        } else {
            "rejected"
        }
    )
}

/// 已发布批次的合并行：`decision=published version=N superseded=...`（设计文档 10.3）。
fn published_line(
    batch: &str,
    report: &quality::QualityReport,
    out: &publish::PublishOutcome,
) -> String {
    let mut line = format!(
        "p1 batch={} records={} pass_rate={:.2} blocker={} warning={} decision=published version={}",
        batch,
        report.records,
        report.pass_rate(),
        report.blocker_count(),
        report.warning_count(),
        out.version
    );
    if let Some(prev) = out.superseded {
        line.push_str(&format!(" superseded={prev}"));
    }
    line
}

/// 访问判定行：`p1 access role=... dataset=... level=... decision=... [reason=...]`。
fn access_line(
    role: DataRole,
    dataset: &str,
    level: Classification,
    scope: &AccessScope,
    meta: &publish::DatasetMeta,
) -> String {
    match publish::authorize(scope, meta) {
        Ok(()) => format!(
            "p1 access role={} dataset={} level={} decision=allowed",
            role.as_str(),
            dataset,
            level.as_str()
        ),
        Err(denied) => format!(
            "p1 access role={} dataset={} level={} decision=denied reason={}",
            role.as_str(),
            dataset,
            level.as_str(),
            denied.reason()
        ),
    }
}

async fn publish_batch(pool: &SqlitePool, dataset: &str, batch: &str) -> publish::PublishOutcome {
    publish::publish(
        pool,
        &PublishRequest {
            dataset_id: dataset.into(),
            batch_id: batch.into(),
            actor: "u-owner".into(),
            correlation_id: "corr-publish".into(),
            at: AT.into(),
        },
    )
    .await
    .unwrap()
}

// ---------------------------------------------------------------------------
// 1. 固定验收集：三份脏批次报告逐字匹配（验收项：固定验收集可重复处理，结果确定）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dirty_batches_report_exactly() {
    let (_d, p) = pool().await;

    let (_, r1) = process(&p, "products/B1", "SRC_PRODUCT", PRODUCTS_B1, None).await;
    assert_eq!(
        report_line("products/B1", &r1),
        "p1 batch=products/B1 records=4 pass_rate=0.75 blocker=4 warning=1 decision=rejected"
    );
    // 逐条 Issue 与设计文档 10.3 的固定预期一致：第 3 行 4 个 Blocker，第 4 行 1 个 Warning
    let blockers: Vec<(i64, &str, &str)> = r1
        .issues
        .iter()
        .filter(|i| i.severity == Severity::Blocker)
        .map(|i| (i.line_no, i.rule.as_str(), i.field.as_str()))
        .collect();
    assert_eq!(
        blockers,
        vec![
            (3, "in_set", "category"),
            (3, "not_null", "id"),
            (3, "not_null", "name"),
            (3, "not_null", "price"),
        ]
    );
    assert_eq!(r1.warning_count(), 1);
    assert!(!r1.publishable(), "含 Blocker 的批次不可发布（INV-02）");

    let (_, r2) = process(&p, "customers/B1", "SRC_CUSTOMER", CUSTOMERS_B1, None).await;
    assert_eq!(
        report_line("customers/B1", &r2),
        "p1 batch=customers/B1 records=6 pass_rate=0.67 blocker=2 warning=1 decision=rejected"
    );
    assert_eq!(r2.blocker_count(), 2);
    assert_eq!(r2.warning_count(), 1);

    // transactions/B1：设计文档 10.3 的固定预期为 blocker=6 / pass_rate=0.25。
    // DEFECT-01 已修复：CSV 表头随批次落库（ingest_batch.csv_header），
    // 清洗逐行重解析时用「表头 + 单行」重组，字段不再丢失。
    let (_, r3) = process(
        &p,
        "transactions/B1",
        "SRC_TRANSACTION",
        TRANSACTIONS_B1,
        None,
    )
    .await;
    assert_eq!(r3.records, 8);
    assert_eq!(
        report_line("transactions/B1", &r3),
        "p1 batch=transactions/B1 records=8 pass_rate=0.25 blocker=6 warning=0 decision=rejected"
    );
    assert_eq!(
        r3.blocker_count(),
        6,
        "DEFECT-01 修复后与设计文档 10.3 一致"
    );
    assert!(!r3.publishable());

    // 干净批次：门禁通过
    let (_, r4) = process(&p, "products/B2", "SRC_PRODUCT", PRODUCTS_B2, None).await;
    assert_eq!(
        report_line("products/B2", &r4),
        "p1 batch=products/B2 records=4 pass_rate=1.00 blocker=0 warning=0 decision=publishable"
    );
    let (_, r5) = process(&p, "customers/B2", "SRC_CUSTOMER", CUSTOMERS_B2, None).await;
    assert_eq!(
        report_line("customers/B2", &r5),
        "p1 batch=customers/B2 records=5 pass_rate=1.00 blocker=0 warning=0 decision=publishable"
    );
}

// ---------------------------------------------------------------------------
// 2. 确定性：两次独立运行逐字相同（验收项：两次独立运行逐字相同）
// ---------------------------------------------------------------------------

/// 跑一遍完整闭环并输出规范化文本（不含任何时间戳/随机量）。
async fn canonical_run(pool: &SqlitePool) -> String {
    let mut out = String::new();

    let (_, r1) = process(pool, "products/B1", "SRC_PRODUCT", PRODUCTS_B1, None).await;
    out.push_str(&report_line("products/B1", &r1));
    out.push('\n');
    let (_, r2) = process(pool, "customers/B1", "SRC_CUSTOMER", CUSTOMERS_B1, None).await;
    out.push_str(&report_line("customers/B1", &r2));
    out.push('\n');
    let (_, rt) = process(
        pool,
        "transactions/B1",
        "SRC_TRANSACTION",
        TRANSACTIONS_B1,
        None,
    )
    .await;
    out.push_str(&report_line("transactions/B1", &rt));
    out.push('\n');

    let (_, r3) = process(pool, "products/B2", "SRC_PRODUCT", PRODUCTS_B2, None).await;
    let v1 = publish_batch(pool, "products", "products/B2").await;
    out.push_str(&published_line("products/B2", &r3, &v1));
    out.push('\n');

    let (_, r4) = process(pool, "customers/B2", "SRC_CUSTOMER", CUSTOMERS_B2, None).await;
    let v2 = publish_batch(pool, "customers", "customers/B2").await;
    out.push_str(&published_line("customers/B2", &r4, &v2));
    out.push('\n');

    // 访问判定（INV-08）：analyst 申请 L3 被拒（最高可见 L2），compliance 申请 L4 通过。
    let versions = publish::list_versions(pool, "customers").await.unwrap();
    let cur = versions
        .iter()
        .find(|v| v.version == v2.version)
        .expect("customers 当前版本存在");
    let meta = publish::DatasetMeta {
        dataset_id: cur.dataset_id.clone(),
        status: cur.status,
        classification: cur.classification,
        org_scope: cur.org_scope.clone(),
    };
    let analyst = AccessScope::new(DataRole::Analyst, "ORG_HQ", Classification::L2Internal);
    out.push_str(&access_line(
        DataRole::Analyst,
        "customers",
        Classification::L3Confidential,
        &analyst,
        &meta,
    ));
    out.push('\n');
    let compliance = AccessScope::new(DataRole::Compliance, "ORG_HQ", Classification::L4Restricted);
    out.push_str(&access_line(
        DataRole::Compliance,
        "customers",
        Classification::L4Restricted,
        &compliance,
        &meta,
    ));
    out.push('\n');

    // 掩码（INV-06）
    out.push_str(&format!(
        "p1 mask field=mobile raw_len={} masked={}\n",
        "13800000001".chars().count(),
        privacy::mask(MaskKind::Phone, "13800000001")
    ));
    out.push_str(&format!(
        "p1 mask field=id_card raw_len={} masked={}\n",
        "110101199001011234".chars().count(),
        privacy::mask(MaskKind::IdCard, "110101199001011234")
    ));

    // 影响分析（固定边表）
    let g = p1::lineage::seed_graph();
    out.push_str(&format!(
        "p1 impact change=rule:normalize_date affected={}\n",
        g.impact("rule:normalize_date", false).join(",")
    ));
    out.push_str(&format!(
        "p1 impact change=source:SRC_PRODUCT affected={}\n",
        g.impact("source:SRC_PRODUCT", false).join(",")
    ));
    out.push_str(&format!(
        "p1 impact change=source:SRC_PRODUCT refs=true affected={}\n",
        g.impact("source:SRC_PRODUCT", true).join(",")
    ));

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
        CORR,
        AT,
    )
    .await
    .unwrap();
    out.push_str(&format!(
        "p1 ticket={} dataset=products version={} field=risk_level key=P0001 status={}\n",
        opened.ticket.ticket_id,
        opened.ticket.version,
        opened.ticket.status.as_str()
    ));
    ticket::triage_ticket(pool, &opened.ticket.ticket_id, "u-admin", CORR, AT)
        .await
        .unwrap();
    ticket::start_fixing(pool, &opened.ticket.ticket_id, "u-admin", CORR, AT)
        .await
        .unwrap();

    let (_, r5) = process(
        pool,
        "products/B3",
        "SRC_PRODUCT",
        PRODUCTS_B3,
        Some("products/B2"),
    )
    .await;
    let v3 = publish_batch(pool, "products", "products/B3").await;
    out.push_str(&published_line("products/B3", &r5, &v3));
    out.push('\n');
    ticket::resolve_ticket(
        pool,
        &opened.ticket.ticket_id,
        "products/B3",
        "u-admin",
        CORR,
        AT,
    )
    .await
    .unwrap();
    let closed = ticket::close_ticket(
        pool,
        &opened.ticket.ticket_id,
        "下游验收通过",
        "u-downstream",
        CORR,
        AT,
    )
    .await
    .unwrap();
    out.push_str(&format!(
        "p1 ticket={} status={} fix_batch={}\n",
        closed.ticket_id,
        closed.status.as_str(),
        closed.fix_batch.unwrap_or_default()
    ));

    // 泄露扫描（INV-07）
    let recs = clean_store::clean_records(pool, "products/B3")
        .await
        .unwrap();
    let sensitive: Vec<p1::record::Record> = recs.iter().map(|(_, r)| r.clone()).collect();
    let sensitive = publish::sensitive_values_of(&sensitive);
    let leaks = publish::scan_leaks(pool, &sensitive, &[]).await.unwrap();
    out.push_str(&format!("p1 audit leaks={}\n", leaks.leaks));

    out
}

#[tokio::test]
async fn repeated_run_is_deterministic() {
    let (_d1, p1) = pool().await;
    let (_d2, p2) = pool().await;
    let a = canonical_run(&p1).await;
    let b = canonical_run(&p2).await;
    assert_eq!(a, b, "两次独立运行输出必须逐字相同");
    // 与冻结基线（fixtures/expected/baseline.txt）逐行比对
    let baseline = include_str!("../fixtures/expected/baseline.txt");
    let expected: Vec<&str> = baseline.lines().filter(|l| !l.trim().is_empty()).collect();
    let actual: Vec<&str> = a.lines().collect();
    assert_eq!(actual.len(), expected.len(), "基线行数不一致");
    for (i, (e, act)) in expected.iter().zip(actual.iter()).enumerate() {
        assert_eq!(e, act, "基线第 {} 行不一致", i + 1);
    }
}

// ---------------------------------------------------------------------------
// 3. 闭环：v1 Superseded、v2 Published、工单关闭（验收项：发现错误→工单→修复→重发）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn closed_loop_publishes_v2_and_closes_ticket() {
    let (_d, p) = pool().await;

    let (_, r) = process(&p, "products/B2", "SRC_PRODUCT", PRODUCTS_B2, None).await;
    assert!(r.publishable());
    let v1 = publish_batch(&p, "products", "products/B2").await;
    assert_eq!(v1.version, 1);
    assert_eq!(v1.superseded, None);

    let opened = ticket::open_downstream_report(
        &p,
        "products",
        v1.version,
        1,
        "P0001",
        "risk_level",
        Severity::Blocker,
        "下游报告：risk_level 应为 R3",
        "app:p3-copilot",
        CORR,
        AT,
    )
    .await
    .unwrap();
    assert_eq!(opened.ticket.ticket_id, "TK-0001");
    assert_eq!(opened.ticket.status.as_str(), "open");
    assert!(opened.created);

    ticket::triage_ticket(&p, "TK-0001", "u-admin", CORR, AT)
        .await
        .unwrap();
    ticket::start_fixing(&p, "TK-0001", "u-admin", CORR, AT)
        .await
        .unwrap();

    let (_, r3) = process(
        &p,
        "products/B3",
        "SRC_PRODUCT",
        PRODUCTS_B3,
        Some("products/B2"),
    )
    .await;
    assert!(r3.publishable());
    let v2 = publish_batch(&p, "products", "products/B3").await;
    assert_eq!(v2.version, 2);
    assert_eq!(v2.superseded, Some(1));

    ticket::resolve_ticket(&p, "TK-0001", "products/B3", "u-admin", CORR, AT)
        .await
        .unwrap();
    let closed = ticket::close_ticket(&p, "TK-0001", "下游验收通过", "u-downstream", CORR, AT)
        .await
        .unwrap();
    assert_eq!(closed.status.as_str(), "closed");
    assert_eq!(closed.fix_batch.as_deref(), Some("products/B3"));

    // 版本状态：v1 Superseded（superseded_by=2），v2 Published
    let versions = publish::list_versions(&p, "products").await.unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0].status.as_str(), "superseded");
    assert_eq!(versions[0].superseded_by, Some(2));
    assert_eq!(versions[1].status.as_str(), "published");

    // diff：v1 → v2 只改了 risk_level 一个字段
    let changes = publish::diff_versions(&p, "products", 1, 2).await.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].record_key, "P0001");
    assert_eq!(changes[0].fields, vec!["risk_level".to_string()]);

    // 事件契约：五类事件中至少出现这四类
    let events = publish::list_events(&p).await.unwrap();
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

// ---------------------------------------------------------------------------
// 4. INV-04：同一数据集同时最多一个 Published
// ---------------------------------------------------------------------------

#[tokio::test]
async fn only_one_published_version_exists() {
    let (_d, p) = pool().await;

    process(&p, "products/B2", "SRC_PRODUCT", PRODUCTS_B2, None).await;
    publish_batch(&p, "products", "products/B2").await;
    process(
        &p,
        "products/B3",
        "SRC_PRODUCT",
        PRODUCTS_B3,
        Some("products/B2"),
    )
    .await;
    publish_batch(&p, "products", "products/B3").await;

    let versions = publish::list_versions(&p, "products").await.unwrap();
    let published = versions
        .iter()
        .filter(|v| v.status.as_str() == "published")
        .count();
    assert_eq!(published, 1, "INV-04：同一数据集同时最多一个 Published");

    // 结构性保证：部分唯一索引存在且生效
    let idx: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='one_published_per_dataset'",
    )
    .fetch_one(&p)
    .await
    .unwrap();
    assert_eq!(idx, 1, "INV-04 依赖 one_published_per_dataset 部分唯一索引");

    // 直接插入第二个 published 必须被数据库拒绝
    let dup = sqlx::query(
        "INSERT INTO dataset_version (dataset_id, version, batch_id, status, record_count, \
         pass_rate, classification, org_scope, published_by, superseded_by) \
         VALUES ('products', 99, 'products/B3', 'published', 1, 1.0, 'L2', 'ORG_HQ', 'u', NULL)",
    )
    .execute(&p)
    .await;
    assert!(dup.is_err(), "INV-04：第二个 published 必须被唯一索引拒绝");

    // 门禁：含 Blocker 的批次发布被拒（INV-02 / E4）
    process(&p, "products/B1", "SRC_PRODUCT", PRODUCTS_B1, None).await;
    let err = publish::publish(
        &p,
        &PublishRequest {
            dataset_id: "products".into(),
            batch_id: "products/B1".into(),
            actor: "u-owner".into(),
            correlation_id: "corr-gate".into(),
            at: AT.into(),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, PublishError::GateRejected { blockers: 4 }));
    // 门禁拒绝不建版本
    let versions = publish::list_versions(&p, "products").await.unwrap();
    assert_eq!(versions.len(), 2);
}

// ---------------------------------------------------------------------------
// 5. INV-08：越权访问一律拒绝且留痕
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unauthorized_access_is_denied_and_audited() {
    let (_d, p) = pool().await;

    process(&p, "customers/B2", "SRC_CUSTOMER", CUSTOMERS_B2, None).await;
    let v = publish_batch(&p, "customers", "customers/B2").await;
    assert_eq!(v.version, 1);

    // customers 含 mobile/name/birth_date → 数据集分级 L3
    let versions = publish::list_versions(&p, "customers").await.unwrap();
    assert_eq!(versions[0].classification.as_str(), "L3");

    // analyst 最高可见 L2 → 越权
    let analyst = AccessScope::new(DataRole::Analyst, "ORG_HQ", Classification::L2Internal);
    let err = publish::read_records(&p, &analyst, "customers", 1, "u-analyst", "corr-deny", AT)
        .await
        .unwrap_err();
    match err {
        PublishError::Denied(d) => assert_eq!(d.reason(), "classification_exceeded"),
        other => panic!("期望 Denied，实际 {other:?}"),
    }

    // 跨机构：同分级但机构不匹配 → org_scope_mismatch
    let other_org = AccessScope::new(
        DataRole::Compliance,
        "ORG_BRANCH",
        Classification::L4Restricted,
    );
    let err = publish::read_records(&p, &other_org, "customers", 1, "u-branch", "corr-deny", AT)
        .await
        .unwrap_err();
    match err {
        PublishError::Denied(d) => assert_eq!(d.reason(), "org_scope_mismatch"),
        other => panic!("期望 Denied，其他 {other:?}"),
    }

    // 合规角色 L4 → 允许，且返回的是掩码后的记录
    let compliance = AccessScope::new(DataRole::Compliance, "ORG_HQ", Classification::L4Restricted);
    let rows = publish::read_records(
        &p,
        &compliance,
        "customers",
        1,
        "u-compliance",
        "corr-ok",
        AT,
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 5);
    let (_, rec) = &rows[0];
    assert_eq!(rec.text("mobile"), Some("138****0001"));
    assert_eq!(rec.text("name"), Some("张*"));

    // 拒绝也留痕：两条 deny 审计 + 一条 read 审计
    let audit = publish::list_audit(&p, None).await.unwrap();
    let denies: Vec<&publish::AuditRecord> = audit.iter().filter(|a| a.action == "deny").collect();
    assert_eq!(denies.len(), 2, "INV-08：每次拒绝都写 deny 审计");
    assert_eq!(denies[0].actor, "u-analyst");
    assert_eq!(denies[0].target, "customers/v1");
    assert_eq!(denies[1].actor, "u-branch");
    assert!(audit
        .iter()
        .any(|a| a.action == "read" && a.actor == "u-compliance"));

    // 角色权限：analyst 不可发布
    assert!(!DataRole::Analyst.can_publish());
    assert!(DataRole::DataOwner.can_publish());
    assert!(DataRole::Admin.can_publish());
}

// ---------------------------------------------------------------------------
// 6. INV-07：审计、事件、日志中敏感原值出现次数为 0
// ---------------------------------------------------------------------------

#[tokio::test]
async fn no_sensitive_value_leaks_anywhere() {
    let (_d, p) = pool().await;

    process(&p, "customers/B2", "SRC_CUSTOMER", CUSTOMERS_B2, None).await;
    publish_batch(&p, "customers", "customers/B2").await;

    let recs = clean_store::clean_records(&p, "customers/B2")
        .await
        .unwrap();
    let raw: Vec<p1::record::Record> = recs.iter().map(|(_, r)| r.clone()).collect();
    let sensitive = publish::sensitive_values_of(&raw);
    assert!(sensitive.contains(&"13800000001".to_string()));
    assert!(sensitive.contains(&"张三".to_string()));

    // 日志只打掩码
    let logs = vec![
        format!(
            "p1 read dataset=customers v1 mobile={} name={}",
            privacy::mask(MaskKind::Phone, "13800000001"),
            privacy::mask(MaskKind::Name, "张三")
        ),
        "p1 publish dataset=customers version=1".to_string(),
    ];
    let report = publish::scan_leaks(&p, &sensitive, &logs).await.unwrap();
    assert_eq!(
        report.leaks, 0,
        "INV-07：审计/事件/日志中敏感原值出现次数必须为 0"
    );
    assert!(report.hits.is_empty());

    // 正向对照：扫描器不是空转——把原值写进日志必须被检出
    let bad_logs = vec!["p1 read mobile=13800000001".to_string()];
    let bad = publish::scan_leaks(&p, &sensitive, &bad_logs)
        .await
        .unwrap();
    assert_eq!(bad.leaks, 1, "扫描器必须能检出泄露");
    assert_eq!(bad.hits, vec!["log#0".to_string()]);

    // 审计表结构上无原值列
    let cols: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('audit_record')")
            .fetch_all(&p)
            .await
            .unwrap();
    assert!(
        !cols.iter().any(|c| c == "value"),
        "audit_record 不得有 value 列"
    );
    assert!(cols.iter().any(|c| c == "target"));

    // 事件载荷只含引用与标识
    let events = publish::list_events(&p).await.unwrap();
    for e in &events {
        let blob = e.payload.to_string();
        for s in &sensitive {
            assert!(!blob.contains(s), "事件载荷泄露原值: {blob}");
        }
    }
}

// ---------------------------------------------------------------------------
// 7. INV-01：同内容重复接入不产生新记录
// ---------------------------------------------------------------------------

#[tokio::test]
async fn duplicate_batch_is_idempotent() {
    let (_d, p) = pool().await;

    let first = ingest::ingest(&p, "products/B2", "SRC_PRODUCT", PRODUCTS_B2, None)
        .await
        .unwrap();
    assert!(matches!(first, IngestOutcome::Created(_)));

    let raw_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM raw_record")
        .fetch_one(&p)
        .await
        .unwrap();
    let batch_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ingest_batch")
        .fetch_one(&p)
        .await
        .unwrap();

    // 同内容、不同批次号 → Duplicate，返回既有批次
    let second = ingest::ingest(&p, "products/B2-dup", "SRC_PRODUCT", PRODUCTS_B2, None)
        .await
        .unwrap();
    match second {
        IngestOutcome::Duplicate(b) => {
            assert_eq!(b.batch_id, "products/B2");
            assert_eq!(b.record_count, 4);
        }
        other => panic!("期望 Duplicate，实际 {other:?}"),
    }

    let raw_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM raw_record")
        .fetch_one(&p)
        .await
        .unwrap();
    let batch_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ingest_batch")
        .fetch_one(&p)
        .await
        .unwrap();
    assert_eq!(raw_before, raw_after, "INV-01：重复接入不产生新记录");
    assert_eq!(batch_before, batch_after, "INV-01：重复接入不产生新批次");

    // 空批次：不写空批次
    let empty = ingest::ingest(&p, "products/B0", "SRC_PRODUCT", "\n\n", None).await;
    assert!(matches!(empty, Err(ingest::IngestError::Empty)));
    let batch_after_empty: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ingest_batch")
        .fetch_one(&p)
        .await
        .unwrap();
    assert_eq!(batch_after_empty, batch_after, "空批次不落库");

    // 解析失败：批次 rejected 落库，记行号，不落业务表
    let bad = ingest::ingest(
        &p,
        "products/BAD",
        "SRC_PRODUCT",
        "{\"id\":\"P1\"}\nnot-json\n",
        None,
    )
    .await;
    match bad {
        Err(ingest::IngestError::Parse { line_no, .. }) => assert_eq!(line_no, 2),
        other => panic!("期望 Parse 行号 2，实际 {other:?}"),
    }
    let status: String =
        sqlx::query_scalar("SELECT status FROM ingest_batch WHERE batch_id='products/BAD'")
            .fetch_one(&p)
            .await
            .unwrap();
    assert_eq!(status, "rejected");
    let bad_raw: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM raw_record WHERE batch_id='products/BAD'")
            .fetch_one(&p)
            .await
            .unwrap();
    assert_eq!(bad_raw, 0, "解析失败不落业务表");
}

// ---------------------------------------------------------------------------
// 8. INV-09：同一问题不产生第二张工单
// ---------------------------------------------------------------------------

#[tokio::test]
async fn duplicate_ticket_returns_existing_id() {
    let (_d, p) = pool().await;

    process(&p, "products/B2", "SRC_PRODUCT", PRODUCTS_B2, None).await;
    let v = publish_batch(&p, "products", "products/B2").await;

    let first = ticket::open_downstream_report(
        &p,
        "products",
        v.version,
        1,
        "P0001",
        "risk_level",
        Severity::Blocker,
        "下游报告：risk_level 应为 R3",
        "app:p3-copilot",
        CORR,
        AT,
    )
    .await
    .unwrap();
    assert!(first.created);
    assert_eq!(first.ticket.ticket_id, "TK-0001");

    // 同一 (dataset, version, record_key, field, rule) 再开一次 → 返回既有工单号
    let second = ticket::open_downstream_report(
        &p,
        "products",
        v.version,
        1,
        "P0001",
        "risk_level",
        Severity::Blocker,
        "下游报告：risk_level 应为 R3",
        "app:p3-copilot",
        CORR,
        AT,
    )
    .await
    .unwrap();
    assert!(!second.created, "INV-09：幂等命中不新建");
    assert_eq!(second.ticket.ticket_id, "TK-0001");

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM issue_ticket")
        .fetch_one(&p)
        .await
        .unwrap();
    assert_eq!(count, 1, "INV-09：同一问题不产生第二张工单");

    // 不同字段 → 新工单
    let third = ticket::open_downstream_report(
        &p,
        "products",
        v.version,
        1,
        "P0001",
        "category",
        Severity::Blocker,
        "下游报告：category 应为 bond",
        "app:p3-copilot",
        CORR,
        AT,
    )
    .await
    .unwrap();
    assert!(third.created);
    assert_eq!(third.ticket.ticket_id, "TK-0002");

    // 状态机：非法迁移被拒（Open 不能直接 Closed）
    let err = ticket::close_ticket(&p, "TK-0001", "跳过修复", "u-downstream", CORR, AT)
        .await
        .unwrap_err();
    assert!(matches!(err, ticket::TicketError::IllegalTransition { .. }));
}

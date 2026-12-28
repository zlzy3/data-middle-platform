//! P1 对抗测试（设计文档 v1.1 第 10.1 节「对抗测试」）
//!
//! 4 组对抗路径，每组对应一条不变量：
//! A. 越权访问（INV-08）—— 角色/分级/机构三重判定，拒绝必留痕
//! B. 跨机构数据混合（INV-12）—— org_scope 单值，混入第二机构即拒绝
//! C. 掩码泄露（INV-06 / INV-07）—— 等长、按 char 切分、原值不出现在审计/事件/日志
//! D. 工单重复（INV-09）—— 同一问题不产生第二张工单，并发下由唯一约束兜底

use p1::clean::{
    CleanPlan, DigitsOnly, EmptyToMissing, MapEnum, MoneyToCents, NormalizeDate, TrimText,
};
use p1::clean_store;
use p1::ingest;
use p1::master::{self, MasterEntry, MasterIndex, OrgScope};
use p1::privacy::{self, Classification, MaskKind};
use p1::publish::{self, AccessScope, DataRole, PublishError, PublishRequest};
use p1::quality::{self, CheckContext, Severity};
use p1::quality_store;
use p1::record::{Record, Value};
use p1::ticket;
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;

const MIGRATION: &str = include_str!("../migrations/001_init.sql");
const AT: &str = "2026-12-28T00:00:00Z";
const CORR: &str = "corr-adv";

const PRODUCTS_B2: &str = include_str!("../fixtures/products_B2.jsonl");
const CUSTOMERS_B2: &str = include_str!("../fixtures/customers_B2.jsonl");

fn plan() -> CleanPlan {
    CleanPlan::new()
        .on("name", TrimText)
        .on("name", EmptyToMissing)
        .on("price", MoneyToCents)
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

async fn process(pool: &SqlitePool, batch: &str, source: &str, raw: &str) {
    ingest::ingest(pool, batch, source, raw, None)
        .await
        .unwrap();
    clean_store::clean_batch(pool, batch, &plan())
        .await
        .unwrap();
    let recs = clean_store::clean_records(pool, batch).await.unwrap();
    let dataset = match source {
        "SRC_PRODUCT" => "products",
        "SRC_CUSTOMER" => "customers",
        _ => "transactions",
    };
    let key = if dataset == "transactions" {
        "txn_id"
    } else {
        "id"
    };
    let issues = quality::check(&recs, &quality::rules_for(dataset), &CheckContext::new(key));
    quality_store::save_issues(pool, batch, &issues)
        .await
        .unwrap();
}

async fn publish_batch(pool: &SqlitePool, dataset: &str, batch: &str) -> publish::PublishOutcome {
    publish::publish(
        pool,
        &PublishRequest {
            dataset_id: dataset.into(),
            batch_id: batch.into(),
            actor: "u-owner".into(),
            correlation_id: "corr-pub".into(),
            at: AT.into(),
        },
    )
    .await
    .unwrap()
}

// ---------------------------------------------------------------------------
// A. 越权访问（INV-08）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_unauthorized_access_is_denied_and_audited() {
    let (_d, p) = pool().await;
    process(&p, "customers/B2", "SRC_CUSTOMER", CUSTOMERS_B2).await;
    publish_batch(&p, "customers", "customers/B2").await;

    // A1 分级不足：analyst 最高 L2，customers 为 L3
    let analyst = AccessScope::new(DataRole::Analyst, "ORG_HQ", Classification::L2Internal);
    let e = publish::read_records(&p, &analyst, "customers", 1, "u-analyst", CORR, AT)
        .await
        .unwrap_err();
    assert!(matches!(e, PublishError::Denied(_)));

    // A2 机构不匹配：同分级但机构不同
    let branch = AccessScope::new(
        DataRole::Compliance,
        "ORG_BRANCH",
        Classification::L4Restricted,
    );
    let e = publish::read_records(&p, &branch, "customers", 1, "u-branch", CORR, AT)
        .await
        .unwrap_err();
    assert!(matches!(e, PublishError::Denied(_)));

    // A3 未发布版本：先判 Published
    let e = publish::read_records(&p, &branch, "customers", 99, "u-branch", CORR, AT)
        .await
        .unwrap_err();
    assert!(matches!(e, PublishError::VersionNotFound { .. }));

    // A4 角色不可发布
    assert!(!DataRole::Analyst.can_publish());
    assert!(!DataRole::Compliance.can_publish());
    assert!(!DataRole::Auditor.can_publish());
    assert!(DataRole::DataOwner.can_publish());
    assert!(DataRole::Admin.can_publish());

    // 拒绝必留痕：两次 deny 审计，且审计不含原值
    let audit = publish::list_audit(&p, None).await.unwrap();
    let denies: Vec<_> = audit.iter().filter(|a| a.action == "deny").collect();
    assert_eq!(denies.len(), 2);
    for d in &denies {
        assert_eq!(d.target, "customers/v1");
        assert!(!d.actor.is_empty());
    }
    // 越权读取不返回任何数据（错误路径不产生 read 审计）
    assert!(!audit.iter().any(|a| a.action == "read"));
}

// ---------------------------------------------------------------------------
// B. 跨机构数据混合（INV-12）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn b_cross_org_mixing_is_rejected() {
    // B1 org_scope 单值：出现第二个机构即 OrgScopeConflict
    let mut r1 = Record::new();
    r1.set("id", Value::text("P0001"));
    r1.set("org_scope", Value::text("ORG_HQ"));
    let mut r2 = Record::new();
    r2.set("id", Value::text("P0002"));
    r2.set("org_scope", Value::text("ORG_BRANCH"));
    let err = master::infer_org_scope(&[r1.clone(), r2.clone()]).unwrap_err();
    assert!(matches!(err, master::MasterError::OrgScopeConflict { .. }));

    // B2 与源登记不一致：期望 ORG_HQ，记录为 ORG_BRANCH
    let expected = OrgScope::new("ORG_HQ").unwrap();
    let err = master::check_org_scope(&[r2.clone()], &expected).unwrap_err();
    assert!(matches!(err, master::MasterError::OrgScopeConflict { .. }));

    // B3 发布前校验：批次内混入第二机构 → 发布被拒，不建版本
    let (_d, p) = pool().await;
    let mixed = concat!(
        "{\"id\":\"P0001\",\"name\":\"稳健债券A\",\"price\":\"100.00\",\"category\":\"fund\",\"risk_level\":\"R2\",\"org_scope\":\"ORG_HQ\"}\n",
        "{\"id\":\"P0002\",\"name\":\"成长股票B\",\"price\":\"200.00\",\"category\":\"stock\",\"risk_level\":\"R3\",\"org_scope\":\"ORG_BRANCH\"}\n",
    );
    process(&p, "products/MIX", "SRC_PRODUCT", mixed).await;
    let err = publish::publish(
        &p,
        &PublishRequest {
            dataset_id: "products".into(),
            batch_id: "products/MIX".into(),
            actor: "u-owner".into(),
            correlation_id: "corr-mix".into(),
            at: AT.into(),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, PublishError::OrgScopeConflict { .. }));
    let versions = publish::list_versions(&p, "products").await.unwrap();
    assert!(versions.is_empty(), "INV-12：跨机构批次不得发布");

    // B4 别名冲突：同一别名指向两个权威键 → 拒绝
    let err = MasterIndex::build([
        MasterEntry::new("products", "P0001", ["SKU-001"]),
        MasterEntry::new("products", "P0002", ["SKU-001"]),
    ])
    .unwrap_err();
    assert!(matches!(err, master::MasterError::AliasConflict { .. }));
}

// ---------------------------------------------------------------------------
// C. 掩码泄露（INV-06 / INV-07）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn c_masking_never_leaks_raw_values() {
    // C1 等长 + 按 char 切分（中文姓名不被截断）
    let cases = [
        (MaskKind::Phone, "13800000001", "138****0001"),
        (MaskKind::IdCard, "110101199001011234", "110101********1234"),
        (
            MaskKind::BankCard,
            "6222021234567890123",
            "6222***********0123",
        ),
        (MaskKind::Name, "张三", "张*"),
        (MaskKind::Name, "欧阳娜娜", "欧***"),
    ];
    for (kind, raw, want) in cases {
        let got = privacy::mask(kind, raw);
        assert_eq!(got, want, "掩码结果不符: {raw}");
        assert_eq!(
            got.chars().count(),
            raw.chars().count(),
            "INV-06：掩码必须等长（按 char）: {raw}"
        );
    }

    // C2 长度 ≤ head+tail 时全掩码，不保留任何原字符
    assert_eq!(privacy::keep_edges("12345", 3, 4), "*****");
    assert_eq!(privacy::keep_edges("", 3, 4), "");
    assert_eq!(privacy::keep_edges("张三", 1, 0), "张*");

    // C3 掩码后记录不含原值
    let mut rec = Record::new();
    rec.set("id", Value::text("C0001"));
    rec.set("name", Value::text("张三"));
    rec.set("mobile", Value::text("13800000001"));
    rec.set("id_card", Value::text("110101199001011234"));
    let masked = privacy::mask_record(&rec);
    assert_eq!(masked.text("mobile"), Some("138****0001"));
    assert_eq!(masked.text("name"), Some("张*"));
    assert_eq!(masked.text("id_card"), Some("110101********1234"));
    assert_eq!(masked.text("id"), Some("C0001"), "L1/L2 非敏感字段原样");

    // C4 端到端：发布后读记录 → 返回掩码；审计/事件/日志中 0 次原值
    let (_d, p) = pool().await;
    process(&p, "customers/B2", "SRC_CUSTOMER", CUSTOMERS_B2).await;
    publish_batch(&p, "customers", "customers/B2").await;

    let scope = AccessScope::new(DataRole::Compliance, "ORG_HQ", Classification::L4Restricted);
    let rows = publish::read_records(&p, &scope, "customers", 1, "u-compliance", CORR, AT)
        .await
        .unwrap();
    for (_, r) in &rows {
        let m = r.text("mobile").unwrap_or("");
        assert!(m.contains('*'), "读接口必须返回掩码: {m}");
        assert_ne!(m, "13800000001");
    }

    let recs = clean_store::clean_records(&p, "customers/B2")
        .await
        .unwrap();
    let raw: Vec<Record> = recs.iter().map(|(_, r)| r.clone()).collect();
    let sensitive = publish::sensitive_values_of(&raw);
    assert!(!sensitive.is_empty());

    let logs = vec![
        format!(
            "p1 read mobile={}",
            privacy::mask(MaskKind::Phone, "13800000001")
        ),
        "p1 publish dataset=customers version=1".to_string(),
    ];
    let report = publish::scan_leaks(&p, &sensitive, &logs).await.unwrap();
    assert_eq!(
        report.leaks, 0,
        "INV-07：审计/事件/日志中敏感原值出现次数必须为 0"
    );

    // 正向对照：扫描器能检出泄露（不是空转）
    let bad = publish::scan_leaks(&p, &sensitive, &["leak 13800000001".to_string()])
        .await
        .unwrap();
    assert_eq!(bad.leaks, 1);

    // 审计表无 value 列（结构性保证）
    let cols: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('audit_record')")
            .fetch_all(&p)
            .await
            .unwrap();
    assert!(!cols.iter().any(|c| c == "value"));
}

// ---------------------------------------------------------------------------
// D. 工单重复（INV-09）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn d_duplicate_ticket_is_idempotent() {
    let (_d, p) = pool().await;
    process(&p, "products/B2", "SRC_PRODUCT", PRODUCTS_B2).await;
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

    // 重复开单 3 次 → 始终返回同一张工单
    for _ in 0..3 {
        let again = ticket::open_downstream_report(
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
        assert!(!again.created);
        assert_eq!(again.ticket.ticket_id, first.ticket.ticket_id);
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM issue_ticket")
        .fetch_one(&p)
        .await
        .unwrap();
    assert_eq!(count, 1, "INV-09：同一问题不产生第二张工单");

    // 结构性保证：唯一约束存在（表级 UNIQUE 在 SQLite 中生成唯一索引）
    let uniq: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_index_list('issue_ticket') WHERE \"unique\" = 1",
    )
    .fetch_one(&p)
    .await
    .unwrap();
    assert!(
        uniq >= 1,
        "INV-09 依赖 UNIQUE(dataset_id, version, record_key, field, rule)"
    );

    // 直接插入重复键必须被数据库拒绝
    let dup = sqlx::query(
        "INSERT INTO issue_ticket (ticket_id, dataset_id, version, record_key, field, rule, \
         reporter, status, fix_batch, resolution) \
         VALUES ('TK-9999', 'products', 1, 'P0001', 'risk_level', 'downstream_report', \
         'app:p3-copilot', 'open', NULL, NULL)",
    )
    .execute(&p)
    .await;
    assert!(dup.is_err(), "INV-09：重复工单键必须被唯一约束拒绝");

    // 状态机：非法迁移被拒
    let err = ticket::close_ticket(
        &p,
        &first.ticket.ticket_id,
        "跳过修复",
        "u-downstream",
        CORR,
        AT,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ticket::TicketError::IllegalTransition { .. }));
}

//! p1 · 阶段 1—8 CLI 演示入口
//!
//! 用法：
//!   p1 demo [db_path]     跑一遍幂等接入 + 清洗链路，输出确定性结果
//!   p1 loop [db_path]     跑一遍完整闭环（接入→清洗→质检→发布→工单→修复→关单）
//!   p1 migrate <db_path>  仅执行迁移
//!   p1 serve [db_path] [addr]  启动管理台（/admin 页面 + /api 接口），默认 127.0.0.1:8080
//!
//! 时点由外部注入（本阶段不写任何时间戳），输出不含 now()。

use std::path::Path;

use p1::clean::{
    CleanPlan, DigitsOnly, EmptyToMissing, MapEnum, MoneyToCents, NormalizeDate, TrimText,
};
use p1::clean_store;
use p1::ingest::{self, IngestOutcome};
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;

const MIGRATION: &str = include_str!("../migrations/001_init.sql");
const MIGRATION_WEB: &str = include_str!("../migrations/002_web.sql");

async fn open_db(path: &str) -> Result<SqlitePool, Box<dyn std::error::Error>> {
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let url = format!("sqlite://{path}?mode=rwc");
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::raw_sql(MIGRATION).execute(&pool).await?;
    sqlx::raw_sql(MIGRATION_WEB).execute(&pool).await?;
    Ok(pool)
}

fn demo_plan() -> CleanPlan {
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

const DEMO_RAW: &str = concat!(
    "{\"id\":\"P0001\",\"name\":\"  甲  \",\"birth_date\":\"2026/12/28\",\"price\":\"19.99\",\"mobile\":\"138-0000-0001\",\"gender\":\"M\"}\n",
    "{\"id\":\"P0002\",\"name\":\"乙\",\"birth_date\":\"20261228\",\"price\":\"100\",\"mobile\":\"139-0000-0002\",\"gender\":\"F\"}\n",
);

async fn demo(db_path: &str) -> Result<(), Box<dyn std::error::Error>> {
    let pool = open_db(db_path).await?;

    // 1. 首次接入 → Created
    let first = ingest::ingest(&pool, "products/B1", "SRC_PRODUCT", DEMO_RAW, None).await?;
    match &first {
        IngestOutcome::Created(b) => println!(
            "p1 ingest batch={} source={} records={} status={} outcome=created",
            b.batch_id, b.source_id, b.record_count, b.status
        ),
        IngestOutcome::Duplicate(b) => println!(
            "p1 ingest batch={} source={} records={} status={} outcome=duplicate",
            b.batch_id, b.source_id, b.record_count, b.status
        ),
    }

    // 2. 同内容重复接入 → Duplicate，不产生新记录（INV-01）
    let second = ingest::ingest(&pool, "products/B1-dup", "SRC_PRODUCT", DEMO_RAW, None).await?;
    println!(
        "p1 ingest batch={} outcome={}",
        second.batch().batch_id,
        if second.is_duplicate() {
            "duplicate"
        } else {
            "created"
        }
    );

    // 3. 空批次 → Empty，不写空批次（INV-02 前置）
    match ingest::ingest(&pool, "products/B0", "SRC_PRODUCT", "\n\n", None).await {
        Err(ingest::IngestError::Empty) => {
            println!("p1 ingest batch=products/B0 outcome=empty_rejected")
        }
        other => println!("p1 ingest batch=products/B0 unexpected={other:?}"),
    }

    // 4. 清洗 → clean_record + clean_flag
    let cleaned = clean_store::clean_batch(&pool, "products/B1", &demo_plan()).await?;
    println!(
        "p1 clean batch={} records={} flags={}",
        cleaned.batch_id, cleaned.record_count, cleaned.flag_count
    );

    // 5. 清洗幂等：再跑一次，结果一致（INV-03）
    let again = clean_store::clean_batch(&pool, "products/B1", &demo_plan()).await?;
    println!(
        "p1 clean batch={} records={} flags={} idempotent={}",
        again.batch_id,
        again.record_count,
        again.flag_count,
        again == cleaned
    );

    let recs = clean_store::clean_records(&pool, "products/B1").await?;
    for (line_no, rec) in &recs {
        // `name` 是 L3 敏感字段：只打印掩码值与字符长度，绝不打印原值（INV-07 / DEFECT-02）。
        let name_masked = match rec.get("name") {
            p1::record::Value::Text(s) => p1::privacy::mask(p1::privacy::MaskKind::Name, s),
            _ => "-".to_string(),
        };
        let name_len = rec.text("name").map(|s| s.chars().count()).unwrap_or(0);
        println!(
            "p1 clean_record line={} id={} name={} name_len={} price_cents={} gender={}",
            line_no,
            rec.text("id").unwrap_or("-"),
            name_masked,
            name_len,
            rec.get("price").as_money().unwrap_or(-1),
            rec.text("gender").unwrap_or("-")
        );
    }

    let flags = clean_store::clean_flags(&pool, "products/B1").await?;
    for (line_no, f) in &flags {
        println!(
            "p1 clean_flag line={} field={} rule={} detail={}",
            line_no, f.field, f.rule, f.detail
        );
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("demo") => {
            let path = args.get(2).map(|s| s.as_str()).unwrap_or("data/p1.db");
            demo(path).await?;
        }
        Some("loop") => {
            let path = args.get(2).map(|s| s.as_str()).unwrap_or("data/p1-loop.db");
            let pool = open_db(path).await?;
            let s = p1::closed_loop::run(&pool).await?;
            println!(
                "p1 ticket={} status={} v1={} v2={} superseded={} leaks={} events={}",
                s.ticket_id,
                s.ticket_status,
                s.v1,
                s.v2,
                s.superseded
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                s.leaks,
                s.events
            );
        }
        Some("migrate") => {
            let path = args.get(2).map(|s| s.as_str()).unwrap_or("data/p1.db");
            open_db(path).await?;
            println!("p1 migrate ok path={path}");
        }
        Some("serve") => {
            let path = args.get(2).map(|s| s.as_str()).unwrap_or("data/p1.db");
            let addr = args.get(3).map(|s| s.as_str()).unwrap_or("127.0.0.1:8080");
            let pool = open_db(path).await?;
            let seeded = p1::web::auth::seed_users(&pool).await?;
            println!("p1 serve db={path} addr={addr} seeded_users={seeded}");
            let listener = tokio::net::TcpListener::bind(addr).await?;
            println!("p1 admin http://{addr}/admin");
            axum::serve(listener, p1::web::router(pool)).await?;
        }
        _ => {
            eprintln!(
                "用法: p1 demo [db_path] | p1 loop [db_path] | p1 migrate <db_path> | p1 serve [db_path] [addr]"
            );
            std::process::exit(2);
        }
    }
    Ok(())
}

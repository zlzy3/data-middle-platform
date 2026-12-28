//! web · 管理页面入口层（设计文档 v1.1 第 8 章，T-80 → T-84）
//!
//! 定位：**现有领域能力的一层薄壳**。本模块不新增业务规则，只把
//! `ingest` / `quality` / `publish` / `ticket` / `lineage` 的既有接口暴露成 HTTP，
//! 再按角色裁剪可见范围。
//!
//! 依赖方向：`web → 领域模块`，不产生反向依赖（3.3 节单向无环约束仍成立）。
//!
//! 四条红线（8.4 节）：
//! - W-INV-1 权限判定只在服务端：`read_records` / `publish` 的 `authorize` 在服务端执行，
//!   越权一律 403 并写 `deny` 审计；前端隐藏按钮只是体验。
//! - W-INV-2 浏览器只见掩码：接口返回前统一过 `privacy::mask`；页面不提供「显示原值」开关。
//! - W-INV-3 写操作幂等：上传 / 发布 / 开单 / 关单都带 `Idempotency-Key`。
//! - W-INV-4 页面不重算业务结论：通过率、门禁、diff 全部读服务端已落库的结果。

pub mod auth;
pub mod dto;
pub mod routes;

use axum::Router;
use sqlx::SqlitePool;

/// 入口层共享状态。只持有连接池——不持有任何业务状态。
#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
}

/// 构建管理页面路由（`/admin` 静态资源 + `/api` JSON 接口）。
pub fn router(pool: SqlitePool) -> Router {
    routes::router(AppState { pool })
}

//! P1 金融数据治理与数据中台 · 阶段 1—8
//!
//! 模块依赖方向（单向无环，见设计文档 3.3）：
//! `record ← clean, ingest`；`ingest` 仅依赖 `record` 与 `sqlx`；
//! `quality ← record, master`；`privacy` 独立；`master ← record`；
//! `lineage` 独立；`publish ← record, quality, privacy, lineage`；
//! `ticket ← publish, lineage`；
//! `web → 领域模块`（L4 入口层，不产生反向依赖）。
//! 阶段 3—4 已实现 quality / privacy / master（开发 B）；
//! 阶段 4—6 已实现 lineage / publish / ticket（开发 C）；
//! 阶段 8 已实现 web 管理页面（开发 D，设计文档 v1.1 第 8 章）。

pub mod clean;
pub mod clean_store;
pub mod closed_loop;
pub mod ingest;
pub mod quality_store;
pub mod record;

pub mod lineage;
pub mod master;
pub mod privacy;
pub mod publish;
pub mod quality;
pub mod ticket;

pub mod web;

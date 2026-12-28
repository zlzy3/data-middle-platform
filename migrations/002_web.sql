-- P1 数据治理 · Web 管理页面（v1.1 第 8 章）补充迁移
-- 说明：app_user / session 两表已在 001_init.sql 中建立（v1.1 新增）。
-- 本文件只补一张「写接口幂等键」表，用于 W-INV-3：
--   上传 / 发布 / 开单 / 关单 带 Idempotency-Key，重复提交返回同一结果，不产生第二条记录。
-- 该表属于 Web 入口层的传输幂等，不承载任何业务不变量（业务幂等仍由
-- UNIQUE(source_id, fingerprint) / one_published_per_dataset / UNIQUE(dataset_id, version, record_key, field, rule) 保证）。

CREATE TABLE IF NOT EXISTS idempotency_key (
    key        TEXT PRIMARY KEY,          -- 请求头 Idempotency-Key 原值
    method     TEXT NOT NULL,
    path       TEXT NOT NULL,
    status     INTEGER NOT NULL,          -- 首次响应的 HTTP 状态码
    body       TEXT NOT NULL,             -- 首次响应的 JSON 信封（原样回放）
    created_at TEXT NOT NULL
);

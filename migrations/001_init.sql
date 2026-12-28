-- P1 金融数据治理与数据中台 · 初始化迁移
-- 依据：设计文档 v1.1 第 4.2 节「核心 DDL」+ 第 8 章 v1.1 新增的 app_user / session 两表
-- 约定：所有时点由外部注入（TEXT），领域层不调用 now()；金额一律为「分」的 INTEGER。

-- ① 接入层 ---------------------------------------------------------------
CREATE TABLE IF NOT EXISTS ingest_batch (
    batch_id     TEXT PRIMARY KEY,
    source_id    TEXT NOT NULL,
    fingerprint  TEXT NOT NULL,
    byte_len     INTEGER NOT NULL,
    record_count INTEGER NOT NULL,
    status       TEXT NOT NULL,          -- received|cleaned|validated|rejected|published
    fix_of       TEXT,
    csv_header   TEXT,                   -- CSV 源表头（逗号分隔）；JSONL 源为 NULL。清洗逐行重解析时复用（DEFECT-01）
    created_at   TEXT,                   -- 预留：外部注入时点，驱动 90 天保留期清理（本期不写）
    UNIQUE (source_id, fingerprint)      -- INV-01：幂等的最后一道防线
);

CREATE TABLE IF NOT EXISTS raw_record (
    batch_id TEXT NOT NULL,
    line_no  INTEGER NOT NULL,           -- 1 起，原始行号
    raw      TEXT NOT NULL,
    PRIMARY KEY (batch_id, line_no)
);

-- ② 清洗层 ---------------------------------------------------------------
CREATE TABLE IF NOT EXISTS clean_record (
    batch_id TEXT NOT NULL,
    line_no  INTEGER NOT NULL,
    payload  TEXT NOT NULL,              -- Record 的 JSON（BTreeMap 保证字段序）
    PRIMARY KEY (batch_id, line_no)
);

CREATE TABLE IF NOT EXISTS clean_flag (
    batch_id TEXT NOT NULL,
    line_no  INTEGER NOT NULL,
    field    TEXT NOT NULL,
    rule     TEXT NOT NULL,
    detail   TEXT NOT NULL,              -- 只记 before/after 的类型与掩码值
    PRIMARY KEY (batch_id, line_no, field, rule)
);

-- ③ 质量层 ---------------------------------------------------------------
CREATE TABLE IF NOT EXISTS quality_issue (
    batch_id TEXT NOT NULL,
    line_no  INTEGER NOT NULL,
    rule     TEXT NOT NULL,
    field    TEXT NOT NULL,
    key      TEXT NOT NULL,
    severity TEXT NOT NULL,              -- warning|blocker
    detail   TEXT NOT NULL,
    PRIMARY KEY (batch_id, line_no, rule, field)
);

-- ④ 主数据与血缘 ---------------------------------------------------------
CREATE TABLE IF NOT EXISTS master_key (
    master TEXT NOT NULL,                -- products|customers
    key    TEXT NOT NULL,
    PRIMARY KEY (master, key)
);

CREATE TABLE IF NOT EXISTS master_alias (
    master TEXT NOT NULL,
    alias  TEXT NOT NULL,
    key    TEXT NOT NULL,
    PRIMARY KEY (master, alias)          -- 别名全局唯一，冲突即拒绝
);

CREATE TABLE IF NOT EXISTS lineage_edge (
    from_node TEXT NOT NULL,             -- source:SRC_PRODUCT / rule:normalize_date / dataset:products
    to_node   TEXT NOT NULL,
    kind      TEXT NOT NULL,             -- derive|reference
    PRIMARY KEY (from_node, to_node, kind)
);

-- ⑤ 发布层 ---------------------------------------------------------------
CREATE TABLE IF NOT EXISTS dataset_version (
    dataset_id     TEXT NOT NULL,
    version        INTEGER NOT NULL,
    batch_id       TEXT NOT NULL,
    status         TEXT NOT NULL,
    record_count   INTEGER NOT NULL,
    pass_rate      REAL NOT NULL,
    classification TEXT NOT NULL,
    org_scope      TEXT NOT NULL,
    published_by   TEXT,
    superseded_by  INTEGER,
    PRIMARY KEY (dataset_id, version)
);

-- INV-04：结构性保证，同一数据集同时最多一个 published
CREATE UNIQUE INDEX IF NOT EXISTS one_published_per_dataset
    ON dataset_version(dataset_id) WHERE status = 'published';

CREATE TABLE IF NOT EXISTS dataset_record (
    dataset_id    TEXT NOT NULL,
    version       INTEGER NOT NULL,
    record_key    TEXT NOT NULL,
    payload       TEXT NOT NULL,
    origin_source TEXT NOT NULL,         -- INV-11：源
    origin_batch  TEXT NOT NULL,         -- INV-11：批次
    origin_line   INTEGER NOT NULL,      -- INV-11：行号
    PRIMARY KEY (dataset_id, version, record_key)
);

-- ⑥ 审计与事件 -----------------------------------------------------------
CREATE TABLE IF NOT EXISTS audit_record (
    audit_id       INTEGER PRIMARY KEY AUTOINCREMENT,
    correlation_id TEXT NOT NULL,
    actor          TEXT NOT NULL,
    action         TEXT NOT NULL,        -- publish|read|deny|open_ticket|close_ticket
    target         TEXT NOT NULL,        -- products/v1 或 products/B1#line=3
    at             TEXT NOT NULL         -- 外部注入的固定时点
    -- 注意：本表没有 value 列。不是「不写」，是「没地方写」。
);

CREATE INDEX IF NOT EXISTS idx_audit_correlation ON audit_record(correlation_id);

CREATE TABLE IF NOT EXISTS event_outbox (
    event_id       TEXT PRIMARY KEY,
    occurred_at    TEXT NOT NULL,
    correlation_id TEXT NOT NULL,
    schema_version INTEGER NOT NULL,     -- 当前固定为 1
    payload        TEXT NOT NULL
);

-- ⑦ 工单 ---------------------------------------------------------------
CREATE TABLE IF NOT EXISTS issue_ticket (
    ticket_id  TEXT PRIMARY KEY,
    dataset_id TEXT NOT NULL,
    version    INTEGER NOT NULL,
    record_key TEXT NOT NULL,
    field      TEXT NOT NULL,
    rule       TEXT NOT NULL,
    reporter   TEXT NOT NULL,
    status     TEXT NOT NULL,
    fix_batch  TEXT,
    resolution TEXT,
    UNIQUE (dataset_id, version, record_key, field, rule)   -- INV-09
);

-- ⑧ Web 管理页面（v1.1 新增，不承载业务不变量） ---------------------------
CREATE TABLE IF NOT EXISTS app_user (
    user_id    TEXT PRIMARY KEY,
    username   TEXT NOT NULL UNIQUE,
    password_hash TEXT NOT NULL,
    role       TEXT NOT NULL,            -- DataRole 枚举
    org_scope  TEXT NOT NULL,
    max_level  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS session (
    token      TEXT PRIMARY KEY,
    user_id    TEXT NOT NULL,
    expires_at TEXT NOT NULL
);

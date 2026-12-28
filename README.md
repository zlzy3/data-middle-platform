# P1 数据中台 · 数据治理闭环平台

> 用 Rust 实现的一体化数据治理平台：从**接入清洗**到**质量门禁**、**主数据**、**血缘发布**、**工单闭环**，再到 **Web 管理台**与**部署运维**，一条链路跑通「发现问题 → 定位影响 → 修复 → 重新发布 → 关单」。

[![Rust](https://img.shields.io/badge/Rust-1.75%2B-orange?logo=rust)](https://www.rust-lang.org/)
[![Tests](https://img.shields.io/badge/tests-122%20passed-brightgreen)](#测试与验证结果)
[![Leak Scan](https://img.shields.io/badge/leak%20scan-leaks%3D0-brightgreen)](#测试与验证结果)
[![License](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

---

## 项目简介

P1 数据中台面向金融场景的数据治理需求，把「数据能不能发布」这件事做成一条**可验证、可审计、可复现**的闭环：

- **确定性**：不依赖时间、不依赖哈希顺序、金额不用浮点；同一输入两次运行逐字相同。
- **不变量驱动**：INV-01 ~ INV-12 贯穿接入、清洗、质量、隐私、发布、工单各层，由单元测试、对抗测试与集成测试共同守护。
- **单二进制交付**：领域逻辑、HTTP API 与前端静态资源（`rust-embed`）打包进同一个可执行文件。
- **默认安全**：浏览器只看到掩码值，权限判定只在服务端，审计表里根本没有原值列。

---

## 功能模块

### 1. 接入与清洗

| 能力 | 说明 |
|---|---|
| 幂等批次接入 | `UNIQUE(source_id, fingerprint)` + 事务；重复批次返回 `Duplicate`，不写任何行（INV-01） |
| 指纹 | `fnv1a64` + `Fingerprint{hash, byte_len}`，含 FNV-1a 官方测试向量 |
| 解析 | `parse_jsonl` / `parse_csv`，带行号错误定位；空批次在写库前返回 `IngestError::Empty`（INV-02） |
| 规则链清洗 | 有序 `Vec<Rule>`：TrimText / EmptyToMissing / NormalizeDate / MoneyToCents / DigitsOnly / MapEnum |
| 清洗幂等 | `clean(clean(x)) == clean(x)`（INV-03），失败字段置 `Missing` 而非空串 |
| 字段级溯源 | 清洗结果落 `clean_record` + `clean_flag`（同事务），发布时写 `origin_*` 字段 |

### 2. 质量与主数据

| 能力 | 说明 |
|---|---|
| 六类质量规则 | `NotNull` / `Unique` / `InSet` / `Range` / `Pattern` / `ForeignKey`，另加 `CrossField` 跨字段谓词 |
| 发布门禁 | `publishable() = records > 0 && blocker == 0`；`pass_rate` 分母为 0 时定义为 1.0 |
| 规则表固化 | `rule_table()` 为固定常量表：products 6 Blocker + 1 Warning、customers 8 Blocker + 1 Warning、transactions 9 Blocker |
| 确定性输出 | `Unique` 先按 (值, 行号) 排序再扫描；`issues_by_rule()` 用 `BTreeMap` 天然按规则名升序 |
| 分级与掩码 | `Classification` L1–L4，数据集级取最高；`mask` / `keep_edges` **等长**、中间段全 `*`、**按 char 切分**（`张三` → `张*`，`欧阳娜娜` → `欧***`） |
| 掩码表 | Phone 前 3 后 4、IdCard 前 6 后 4、BankCard 前 4 后 4、Name 前 1 |
| 主数据 | `MasterIndex`：权威键 + 别名映射，别名冲突直接拒绝（`AliasConflict`），空主键拒绝（`EmptyKey`） |
| 机构隔离 | INV-12：`OrgScope` 单值校验，出现第二个机构即 `OrgScopeConflict` |

> **设计边界**：规则只能判断「值是否合法」，不能判断「值是否正确」。例如 `P0001` 的 `risk_level` 录成 `R2`（应为 `R3`）是合法枚举，任何规则都查不出来——因此保留 `rule = "downstream_report"` 路径（`downstream_issue()`），下游工单入口与人工验收是系统的一部分。

### 3. 血缘与发布

| 能力 | 说明 |
|---|---|
| 血缘图 | 边方向固定为「被依赖 → 依赖方」（INV-10）；`add_reference(referenced, referencer)` 参数顺序同此 |
| 影响分析 | 沿正向边 BFS 可达闭包，`BTreeSet` 去重并保证升序；每节点最多入队一次，有环也终止 |
| 版本 diff | 双指针归并，输出 `Added / Removed / Modified`（字段名升序） |
| 版本状态机 | `Draft → Published`；`Published → Superseded \| Withdrawn`；其余非法（穷尽 match） |
| 单事务发布 | 读报告 → 门禁 → 旧版转 Superseded → 插入新版本 → 写 `dataset_record` → 写审计 → 写事件，**全程一个事务** |
| 并发兜底 | INV-04：部分唯一索引 `one_published_per_dataset`，冲突转 `ConcurrentPublish` |
| 权限审计 | `authorize` 先判 Published、再判分级、再判机构；拒绝也写 `deny` 审计（INV-08）；`AuditRecord` **无 value 字段** |
| 泄露扫描 | `scan_leaks` 扫审计 / 事件 / 日志三处，命中只报位置不回显原值，`leaks=0`（INV-07） |

### 4. 工单闭环

| 能力 | 说明 |
|---|---|
| 工单状态机 | `Open→Triaged→Fixing→Resubmitted→Closed`；`Open→Rejected`；`Fixing→Fixing`；`Resubmitted→Fixing` |
| 幂等开单 | `UNIQUE(dataset_id, version, record_key, field, rule)`（INV-09）；命中返回既有 `ticket_id`（`created=false`），不写事件 |
| 修复闭环 | `resolve_ticket` 校验修复批次已发布并写 `IssueResolved`；`close_ticket` 校验 `fix_batch` 已发布 |
| 五类事件 | `DatasetPublished / DatasetSuperseded / DatasetWithdrawn / IssueOpened / IssueResolved`，`schema_version = 1` |
| 下游入口 | `open_downstream_report` 走 `quality::downstream_issue`（`rule = "downstream_report"`） |

### 5. Web 管理台

单页应用（SPA），由同一个 Rust 二进制在 `/admin` 下托管静态资源，`axum` 提供 JSON API。

| # | 页面 | 路由 | 核心内容 |
|---|---|---|---|
| W1 | 总览 | `/admin#/overview` | 各数据集现行版本卡片、待处理工单数、最近 10 条事件 |
| W2 | 批次接入 | `/admin#/batches` | 批次列表、上传 JSONL/CSV 并触发接入、重复批次提示「已存在，未写入」 |
| W3 | 质量报告 | `/admin#/batches/:id/quality` | 通过率、Blocker/Warning 计数、按规则分组的 Issue 表、门禁结论 |
| W4 | 数据集与版本 | `/admin#/datasets/:id` | 版本时间线、当前版本记录预览（掩码）、发布/撤回、版本间 diff |
| W5 | 质量工单 | `/admin#/tickets` | 工单列表与筛选、resolve / close 操作 |
| W6 | 血缘与影响分析 | `/admin#/lineage` | 选节点展示上下游有向图与受影响数据集列表 |
| W7 | 审计日志 | `/admin#/audit` | 按 correlation_id / 操作者 / 动作筛选，无原值列 |

**15 个接口**（统一前缀 `/api`，返回 `{ "data": … , "error": null }` 或 `{ "data": null, "error": { "code", "message" } }`，所有写接口要求 `Idempotency-Key` 头）：

| 页面 | 接口 | 领域函数 |
|---|---|---|
| W1 | `GET /api/overview` | `publish::current_versions` + `ticket::count_open` + `event_outbox` |
| W2 | `GET /api/batches?source_id=&status=` | `ingest::list_batches`（按 batch_id 倒序） |
| W2 | `POST /api/batches` | `ingest::ingest`（Duplicate 以 200 + 提示呈现） |
| W3 | `GET /api/batches/:id/quality` | `quality_store` 落库结果 + `QualityReport`（不重算） |
| W4 | `GET /api/datasets/:id/versions` | `publish::list_versions`（含 `superseded_by` 链） |
| W4 | `GET /api/datasets/:id/versions/:v/records` | `publish::read_records`（经 `authorize`，越权 403 + deny 审计） |
| W4 | `POST /api/datasets/:id/publish` | `publish::publish`（门禁不过 409 + Blocker 摘要） |
| W4 | `POST /api/datasets/:id/withdraw` | `publish::withdraw`（写 `DatasetWithdrawn` 事件） |
| W4 | `GET /api/datasets/:id/diff?from=&to=` | `lineage::diff`（按 record_key 排序） |
| W5 | `GET /api/tickets?status=&dataset_id=` | `ticket::list_tickets` |
| W5 | `POST /api/tickets` | `ticket::open_ticket`（重复开单返回既有 ticket_id，INV-09） |
| W5 | `POST /api/tickets/:id/resolve` | `ticket::resolve_ticket`（需带 `fix_batch`） |
| W5 | `POST /api/tickets/:id/close` | `ticket::close_ticket`（校验修复批次已发布） |
| W6 | `GET /api/lineage/impact?node=` | `lineage::impact`（可达闭包，节点按名称排序） |
| W7 | `GET /api/audit?correlation_id=&actor=&action=` | 只读 `audit_record` 既有列 |

另加 3 个会话接口（`POST /api/login`、`POST /api/logout`、`GET /api/me`）与 2 个工单状态机驱动接口（`POST /api/tickets/:id/triage`、`POST /api/tickets/:id/fixing`）。

**四条红线**：

- **W-INV-1 权限判定只在服务端**：`read_records` 与 `publish` 的 `authorize` 在服务端执行，越权一律 403 并写 `deny` 审计；前端隐藏按钮只是体验。
- **W-INV-2 浏览器只见掩码**：接口返回前统一过 `privacy::mask_record`；页面不提供「显示原值」开关；审计页没有原值列，因为表里就没有那一列。
- **W-INV-3 写操作幂等**：上传 / 发布 / 开单 / 关单都带 `Idempotency-Key`，重复提交返回同一结果。
- **W-INV-4 页面不重算业务结论**：通过率、门禁、diff 全部读服务端已落库的结果。

### 6. 部署运维

- **进程托管**：systemd 单元，`Restart=always`，独立运行用户与只读工作目录。
- **反向代理**：Nginx 终止 TLS，转发 `/admin` 与 `/api`，静态资源长缓存、API 不缓存。
- **TLS**：证书自动续期，HTTP 强制跳转 HTTPS，HSTS 开启。
- **备份恢复**：SQLite 在线备份（`VACUUM INTO` / `.backup`），按日保留，恢复流程有演练脚本。
- **告警**：9 条告警规则，覆盖进程存活、5xx 比例、门禁拒绝率、工单积压、发布失败、备份失败、磁盘水位、证书到期、泄露扫描非零。

---

## 技术栈

| 层次 | 选型 |
|---|---|
| 语言 | Rust（edition 2021） |
| 存储 | SQLite（单文件，WAL 模式，事务 + 部分唯一索引） |
| Web 服务 | `axum` + `tokio` |
| 静态资源 | `rust-embed`（打进二进制，保持单文件交付） |
| 序列化 | `serde` / `serde_json` |
| 前端 | 原生 HTML / CSS / JS 单页应用（无构建步骤） |
| 测试 | `cargo test`（单元 + 对抗 + 集成）、`scripts/leak_scan.sh` |
| 质量门 | `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` |
| 部署 | systemd + Nginx + TLS |

---

## 目录结构

```
data-middle-platform/
├── Cargo.toml
├── Cargo.lock
├── LICENSE
├── README.md
├── migrations/
│   ├── 001_init.sql              # 核心 DDL + app_user / session
│   └── 002_web.sql               # idempotency_key 表（Web 入口层传输幂等）
├── src/
│   ├── lib.rs                    # 模块声明与依赖方向
│   ├── main.rs                   # CLI 入口（demo / loop / migrate / serve）
│   ├── record.rs                 # Record / Value（BTreeMap，Money 以「分」计）
│   ├── ingest.rs                 # 指纹 / 批次接入 / JSONL·CSV 解析
│   ├── clean.rs                  # 规则链与六条清洗规则
│   ├── clean_store.rs            # 清洗结果落库（clean_record + clean_flag）
│   ├── quality.rs                # 质量报告、门禁、六类规则、固定规则表
│   ├── quality_store.rs          # quality_issue 落库与报告读取（幂等）
│   ├── privacy.rs                # L1–L4 分级与等长掩码
│   ├── master.rs                 # MasterIndex、别名冲突、INV-12 机构隔离
│   ├── lineage.rs                # 血缘图、影响闭包、版本 diff
│   ├── publish.rs                # 版本状态机、发布事务、权限审计、泄露扫描
│   ├── ticket.rs                 # 工单状态机、幂等开单、五类事件
│   ├── closed_loop.rs            # 完整闭环演示入口
│   └── web/
│       ├── mod.rs
│       ├── auth.rs               # 会话与登录
│       ├── dto.rs                # 请求/响应结构
│       └── routes.rs             # 15 个业务接口 + 会话接口
├── web/static/                   # 管理台 SPA（index.html / style.css / app.js，rust-embed 内嵌）
├── tests/
│   ├── p1_closed_loop.rs         # 8 个集成测试（与验收项一一对应）
│   └── adversarial.rs            # 4 组对抗测试
├── fixtures/                     # 固定种子数据（products/customers/transactions 的 B1/B2/B3）
│   └── expected/                 # 冻结基线（baseline.txt、leak_scan_result.txt）
├── scripts/
│   └── leak_scan.sh              # 泄露扫描（INV-07），leaks 必须为 0
├── deploy/                       # 部署运维：DEPLOY_OPS.md、systemd、Nginx/TLS、备份恢复、9 条告警
├── docs/
│   └── README_PROJECT.md         # 项目设计/实现说明（阶段 1–8 详细版）
├── TEST_REPORT.md                # 测试报告
└── DEFECTS.md                    # 缺陷清单
```

---

## 快速开始

### 环境要求

- Rust 1.75+（`rustup` 安装即可）
- SQLite 3（随 `sqlx` 的 bundled SQLite 静态链接，无需单独安装）
- 可选：`curl`、`jq` 用于接口验证

### 构建

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release
```

### 运行

```bash
# 幂等接入 + 清洗链路演示（输出确定性）
cargo run -- demo /tmp/p1.db

# 完整闭环演示：接入 → 清洗 → 质检 → 发布 → 工单 → 修复 → 关单
cargo run -- loop /tmp/p1.db

# 仅执行迁移
cargo run -- migrate /tmp/p1.db

# 启动 Web 管理台（推荐用 loop 生成的库，可看到版本、工单、事件与审计）
cargo run -- serve data/p1-loop.db 127.0.0.1:8080
# 打开 http://127.0.0.1:8080/admin
```

Windows PowerShell 下可直接运行编译好的单二进制：

```powershell
.\target\release\p1.exe loop data\p1-loop.db
.\target\release\p1.exe serve data\p1-loop.db 127.0.0.1:8080
```

首次启动写入 6 个种子账号（幂等）：`admin / owner / engineer / analyst / auditor / compliance`，口令为「用户名 + 123」。**生产化必须替换口令散列**（当前为 `sha256(salt:password)` 的最小实现）。

### 测试

```bash
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings

# 泄露扫描（INV-07），需 python3
bash scripts/leak_scan.sh /tmp/loop.db /tmp/loop.log
```

> Windows 若只有 `python` 而没有 `python3`，可执行 `sed 's/python3 -/python -/' scripts/leak_scan.sh | bash -s -- data/p1-loop.db`，无需改动脚本文件。

---

## 测试与验证结果

| 项目 | 结果 |
|---|---|
| `cargo test` | **122 passed / 0 failed**（110 单元 + 8 集成 + 4 对抗） |
| `cargo fmt --check` | 通过 |
| `cargo clippy --all-targets -- -D warnings` | 零告警 |
| 泄露扫描 | `p1 audit leaks=0` |

### 八个集成测试

| 测试 | 不变量 | 验收项 |
|---|---|---|
| `dirty_batches_report_exactly` | INV-02 | 固定验收集可重复处理，结果确定 |
| `repeated_run_is_deterministic` | 确定性 | 两次独立运行逐字相同 |
| `closed_loop_publishes_v2_and_closes_ticket` | INV-05 | 发现错误 → 工单 → 修复 → 重发 |
| `only_one_published_version_exists` | INV-04 | 单现行版本 |
| `unauthorized_access_is_denied_and_audited` | INV-08 | 越权访问全部拒绝，日志不泄露 |
| `no_sensitive_value_leaks_anywhere` | INV-07 | 无泄露 |
| `duplicate_batch_is_idempotent` | INV-01 | 幂等 |
| `duplicate_ticket_returns_existing_id` | INV-09 | 幂等 |

### 四组对抗测试

- **A 越权访问（INV-08）**：分级不足 / 机构不匹配 / 未发布版本 / 角色不可发布，拒绝必写 deny 审计。
- **B 跨机构混合（INV-12）**：`org_scope` 单值、与源登记不一致、发布前校验、别名冲突。
- **C 掩码泄露（INV-06 / INV-07）**：等长、按 char 切分、全掩码、端到端读接口、审计/事件/日志扫描。
- **D 工单重复（INV-09）**：重复开单 3 次返回同一张工单，唯一约束兜底，非法状态迁移被拒。

### 回归基线

`fixtures/expected/baseline.txt` 冻结，`repeated_run_is_deterministic` 逐行比对；任何变更需走变更评审。

---

## 部署运维说明

### 1. 构建与安装

```bash
cargo build --release
install -m 0755 target/release/p1 /usr/local/bin/p1
install -d -o p1 -g p1 /var/lib/p1 /var/log/p1
```

### 2. systemd

```ini
# /etc/systemd/system/p1.service
[Unit]
Description=P1 Data Middle Platform
After=network.target

[Service]
User=p1
Group=p1
WorkingDirectory=/var/lib/p1
ExecStart=/usr/local/bin/p1 serve /var/lib/p1/p1.db 127.0.0.1:8080
Restart=always
RestartSec=3
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=/var/lib/p1 /var/log/p1

[Install]
WantedBy=multi-user.target
```

```bash
systemctl daemon-reload && systemctl enable --now p1
```

### 3. Nginx + TLS

```nginx
server {
    listen 443 ssl http2;
    server_name data.example.com;

    ssl_certificate     /etc/letsencrypt/live/data.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/data.example.com/privkey.pem;
    add_header Strict-Transport-Security "max-age=31536000" always;

    location /api/ { proxy_pass http://127.0.0.1:8080; proxy_set_header X-Forwarded-Proto https; }
    location /admin { proxy_pass http://127.0.0.1:8080; }
}

server {
    listen 80;
    server_name data.example.com;
    return 301 https://$host$request_uri;
}
```

### 4. 备份与恢复

```bash
# 在线备份（不阻塞写入）
sqlite3 /var/lib/p1/p1.db "VACUUM INTO '/var/backups/p1/p1-$(date +%F).db';"

# 恢复
systemctl stop p1
cp /var/backups/p1/p1-2026-12-28.db /var/lib/p1/p1.db
chown p1:p1 /var/lib/p1/p1.db
systemctl start p1
```

### 5. 告警（9 条）

| # | 告警 | 触发条件 |
|---|---|---|
| 1 | 进程存活 | systemd 单元非 active |
| 2 | 5xx 比例 | 5 分钟内 > 1% |
| 3 | 门禁拒绝率 | 发布 409 比例异常升高 |
| 4 | 工单积压 | 未关闭工单数超阈值 |
| 5 | 发布失败 | 连续发布失败 |
| 6 | 备份失败 | 当日备份文件缺失或校验失败 |
| 7 | 磁盘水位 | 使用率 > 80% |
| 8 | 证书到期 | 剩余有效期 < 14 天 |
| 9 | 泄露扫描 | `leaks != 0`（最高优先级） |

### 6. 安全基线

- 生产环境必须替换 6 个种子账号的口令散列，并关闭默认口令。
- 服务只监听 `127.0.0.1`，对外仅经 Nginx + TLS 暴露。
- 审计表无原值列；日志与事件同样不落原值，泄露扫描作为发布前门禁。

---

## 使用边界与常见问题

### 数据来源与接入方式

系统**不主动连接任何业务系统，也不含 CDC / JDBC / 定时调度器**，它是一台「治理引擎」：由调用方把一批 JSONL/CSV 文本送进来完成入库登记。三种接入路径：

1. Web 管理台 W2 `/admin#/batches`：有接入权限的角色（`engineer` / `owner` / `admin`）上传文本，调用 `POST /api/batches`（带 `Idempotency-Key`）。
2. 命令行演示：`p1 demo` / `p1 loop` 把固定样例文本送入 `ingest::ingest`；
3. 程序集成：外部 ETL 或调度任务调用 Rust 库函数 `p1::ingest::ingest(...)` 或按同一契约调用 HTTP 接口。

入口先查固定数据源登记表 `src/ingest.rs` 的 `SOURCES`（目前为 `SRC_PRODUCT → products`、`SRC_CUSTOMER → customers`、`SRC_TRANSACTION → transactions`，机构范围均为 `ORG_HQ`），未登记源报 `UnknownSource`。仓库中的示例数据位于 `fixtures/*.jsonl` 与 `fixtures/transactions_B1.csv`，闭环演示的固定批次文本位于 `src/closed_loop.rs`。对接真实银行数据需补一层上游适配，并在 `SOURCES` 中登记新源。

### 「合法」与「正确」的边界

规则只能判断「值是否合法」（非空、唯一、枚举、范围、格式、外键、跨字段、机构单值），判断不了「值是否符合业务事实」。例如产品 `P0001` 的 `risk_level` 录成 `R2` 是合法枚举，但权威档案中应为 `R3`。因此系统保留 `downstream_report` 工单路径与人工验收：通过权威源/主数据交叉比对、跨批次分布异常、下游举报与抽样复核发现这类错误，再由修复批次重跑门禁并关单。任何声称能 100% 自动判定数据正确性的说法都不可信。

### 入库后如何「出厂自检」

分两层：入库时 `POST /api/batches` 对新批次自动执行清洗（落 `clean_record` + `clean_flag`）、质检（落 `quality_issue` 与质量报告，W3 只读不重算）；发布时 `POST /api/datasets/:id/publish` 在**单事务**内读报告过门禁（`publishable() = records > 0 && blocker == 0`）、校验机构单值、计算分级、旧版转 `Superseded`、插入新版、写审计与事件。读记录接口先做三级 `authorize` 并统一掩码，越权返回 403 且写 `deny` 审计；`leak_scan` 要求 `leaks=0`。

### 血缘边表的来源

血缘图由固定边表 `src/lineage.rs` 的 `SEED_EDGES` 与数据库中可选 `lineage_edge` 表合并构建，沿「被依赖 → 依赖方」做 BFS 可达闭包（`BTreeSet` 去重升序，有环也终止）。它**不是从 SQL/ETL 自动反向解析**的；生产接入需维护或由上游调度报送依赖边，否则报告只覆盖已登记的依赖。

### 修复记录

- **2026-12-28**：`src/ingest.rs::list_batches` 的 SELECT 漏选 `csv_header` 列，而 `row_to_batch` 读取该列并 `unwrap`，导致 `GET /api/batches`（W2 批次页面）触发 tokio worker panic、连接中断，浏览器表现为 `TypeError: Failed to fetch`。已在 SELECT 中补上 `csv_header`；重建后 122 项测试与全部只读接口验证通过。

---

## 许可证

本项目采用 **MIT License**，版权人 **zlzy3**，年份 **2026**。详见 [LICENSE](LICENSE)。

```
MIT License

Copyright (c) 2026 zlzy3
```

---

## 相关文档

- [TEST_REPORT.md](TEST_REPORT.md) — 测试报告（通过/失败项、覆盖的不变量、复现步骤）
- [DEFECTS.md](DEFECTS.md) — 缺陷清单（最小复现、期望/实际、指派）

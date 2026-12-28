# P1 金融数据治理与数据中台 · 阶段 1—6

依据设计文档 v1.1（第 4—6 章、第 10 章测试策略、第 11 章 WBS）实现 **T-00 → T-62**：
工程脚手架、数据模型与建表迁移，`record` / `ingest` / `clean` 三个模块的幂等接入与规则链，
阶段 3—4 的 `quality` / `privacy` / `master`（六类质量规则、等长掩码、主数据索引），
以及阶段 4—6 的 `lineage` / `publish` / `ticket`（血缘与 diff、版本状态机与发布事务、权限审计、工单闭环）。

## 构建与运行

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo build
cargo test                      # 106 个单元测试
cargo run -- demo /tmp/p1.db    # 幂等接入 + 清洗链路演示（输出确定性）
cargo run -- loop /tmp/p1.db    # 完整闭环演示（接入→清洗→质检→发布→工单→修复→关单）
cargo run -- migrate /tmp/p1.db # 仅执行迁移
cargo fmt --check && cargo clippy --all-targets -- -D warnings
```

## 目录结构

```
p1-data-governance/
├── Cargo.toml
├── migrations/001_init.sql     # 第 4.2 节核心 DDL + v1.1 的 app_user / session
└── src/
    ├── lib.rs                  # 模块声明与依赖方向
    ├── record.rs               # T-20 Record / Value
    ├── ingest.rs               # T-10 指纹 / T-11 ingest / T-12 解析
    ├── clean.rs                # T-21 规则链 / T-22 五条规则
    ├── clean_store.rs          # 清洗结果落库（clean_record + clean_flag，同事务）
    ├── quality.rs              # T-30 报告与门禁 / T-31 六类规则 / T-33 规则表
    ├── quality_store.rs        # 质量 Issue 落库与报告读取（quality_issue，幂等）
    ├── privacy.rs              # T-32 分级 L1—L4 与等长掩码
    ├── master.rs               # T-40 MasterIndex 与 INV-12 机构隔离
    ├── lineage.rs              # T-41 血缘图与影响分析 / T-42 diff 与固定边表
    ├── publish.rs              # T-50 状态机 / T-51 发布事务 / T-52 权限审计 / T-53 泄露扫描
    ├── ticket.rs               # T-60 工单状态机与幂等开单 / T-61 修复闭环与事件
    ├── closed_loop.rs          # T-62 完整闭环演示入口
    └── main.rs                 # CLI 演示入口
```

## 模块与任务对应

| 任务 | 产出 | 位置 |
|---|---|---|
| T-00 | Cargo 项目、九个模块骨架、依赖锁定 | `Cargo.toml`、`src/lib.rs` |
| T-01 | 建表迁移（含 INV-01 唯一约束、INV-04 部分唯一索引） | `migrations/001_init.sql` |
| T-10 | `fnv1a64`、`Fingerprint{hash,byte_len}` + 4 个单测 | `src/ingest.rs` |
| T-11 | `ingest()`：查源→指纹→查重→事务落库；唯一约束冲突转 `Duplicate` | `src/ingest.rs` |
| T-12 | `parse_jsonl` / `parse_csv`（带行号错误）、`IngestError::Empty` | `src/ingest.rs` |
| T-20 | `Record`（`BTreeMap`，`Default`）、`Value{Text,Int,Money,Date,Missing}` | `src/record.rs` |
| T-21 | `CleanPlan`（有序 `Vec`）、`CleanFlag`、失败置 `Missing`、幂等 | `src/clean.rs` |
| T-22 | TrimText / EmptyToMissing / NormalizeDate / MoneyToCents / DigitsOnly / MapEnum | `src/clean.rs` |
| T-30 | `Issue` / `Severity` / `QualityReport`、`publishable()` 门禁、`issues_by_rule()` | `src/quality.rs` |
| T-31 | 六类规则：NotNull / Unique（排序版）/ InSet / Range / Pattern / ForeignKey / CrossField | `src/quality.rs` |
| T-32 | `Classification` L1—L4、`MaskKind`、`mask` / `keep_edges` + 4 组对抗测试 | `src/privacy.rs` |
| T-33 | 规则表常量固化（products 6B+1W / customers 8B+1W / transactions 9B） | `src/quality.rs` |
| T-40 | `MasterIndex`：权威键、别名、`AliasConflict` 拒绝；`org_scope` 单值校验 | `src/master.rs` |
| T-41 | `LineageGraph`、`add_edge` / `add_reference`、`impact` 可达闭包（含环） | `src/lineage.rs` |
| T-42 | `diff` 双指针归并、`SEED_EDGES` 固定边表、`diff_versions` | `src/lineage.rs`、`src/publish.rs` |
| T-50 | 版本状态机 `Draft→Published→Superseded|Withdrawn`、`PublishError` | `src/publish.rs` |
| T-51 | `publish` 单事务：门禁→旧版 Superseded→新版→审计→事件 | `src/publish.rs` |
| T-52 | `authorize`、`read_records`（拒绝也写 deny 审计）、`AuditRecord` | `src/publish.rs` |
| T-53 | `scan_leaks`：审计 / 事件 / 日志三处扫描，`leaks=0` | `src/publish.rs` |
| T-60 | 工单状态机、`open_ticket` 幂等（INV-09）、`downstream_report` 入口 | `src/ticket.rs` |
| T-61 | `resolve_ticket` / `close_ticket`、`EventEnvelope` 五类事件 | `src/ticket.rs` |
| T-62 | 完整闭环演示入口（`p1 loop`） | `src/closed_loop.rs`、`src/main.rs` |

## 三条硬约束的落实

- **不依赖时间**：领域层不调用 `now()`；`ingest_batch.created_at` 仅预留列，本阶段不写。
- **不依赖哈希顺序**：`Record` 用 `BTreeMap`；规则链用有序 `Vec`；落库读取一律 `ORDER BY`。
- **金额不用浮点**：`Value::Money(i64)` 单位「分」；`parse_money_cents` 按字符串拆整数/小数段。

## 不变量

- **INV-01**：`UNIQUE(source_id, fingerprint)` + 事务；重复接入返回 `Duplicate`，不写任何行。
- **INV-02 前置**：空批次在写库前返回 `IngestError::Empty`，不写空批次。
- **INV-03**：`clean(clean(x)) == clean(x)`，由 `clean_is_idempotent` 等单测覆盖。

## 阶段 3—4 实现要点

### quality（T-30 / T-31 / T-33）

- **六类规则**：`NotNull`、`Unique`、`InSet`、`Range`、`Pattern`、`ForeignKey`，另加 `CrossField`（跨字段谓词）。
- **确定性**：`Unique` 先按 (值, 行号) 排序再扫描（O(n log n)），输出按行号升序可复现；
  `issues_by_rule()` 用 `BTreeMap` 累加，天然按规则名升序。
- **门禁**：`publishable() = records > 0 && blocker == 0`；`pass_rate` 分母为 0 时定义为 1.0。
- **规则表**：`rule_table()` 为固定常量表，不在运行时生成；
  products 6 Blocker + 1 Warning、customers 8 Blocker + 1 Warning、transactions 9 Blocker。
- **设计边界**：规则只能判断「值是否合法」，不能判断「值是否正确」。
  P0001 的 `risk_level` 录成 R2（应为 R3）是合法枚举，任何规则都查不出来——
  因此保留 `rule = "downstream_report"` 路径（`downstream_issue()`），下游工单入口与人工验收是系统的一部分。

### privacy（T-32）

- 字段级分级 `Classification{L1Public..L4Restricted}`，数据集级取最高（`dataset_classification`）。
- `mask(kind, raw)` / `keep_edges(raw, head, tail)`：**等长**、中间段全 `*`、
  长度 ≤ head+tail 时全掩码、**按 char 而非字节切分**（中文姓名不被截断、长度不泄露）。
- 掩码表：Phone 前 3 后 4（`138****0001`）、IdCard 前 6 后 4（`110101********1234`）、
  BankCard 前 4 后 4、Name 前 1（`张*` / `欧***`）。
- 4 组对抗测试：等长、短值全掩码、中文按 char 切分、中间段不含原字符。

### master（T-40）

- `MasterIndex::build(entries)`：权威键集合 + 别名映射，均用 `BTree*` 保证顺序确定。
- `resolve(raw)` / `resolve_in(master, raw)` / `contains_key`；别名冲突直接拒绝（`AliasConflict`），
  同别名同键幂等，空主键拒绝（`EmptyKey`）。
- **INV-12**：`OrgScope` 单值 + `check_org_scope` / `infer_org_scope` 发布前校验，
  出现第二个机构即 `OrgScopeConflict`。

## 测试覆盖（106 个）

- 指纹 4 个（含 FNV-1a 官方测试向量）
- 解析 5 个（JSONL/CSV 行号、坏行、空输入）
- 接入 7 个（创建、重复幂等、空批次、未知源、解析失败 Rejected、CSV、fix_of）
- 记录模型 5 个（Missing≠空串、字段序、Money 分、JSON 往返、Default）
- 规则与规则链 13 个（五规则、顺序、失败置 Missing、幂等）
- 清洗落库 2 个（clean_record + clean_flag、重复清洗幂等）
- 质量报告与门禁 3 个（records>0、blocker==0、pass_rate 分母为 0、issues_by_rule 排序）
- 六类规则 8 个（NotNull / Unique 排序版 / InSet / Range / Pattern / ForeignKey / CrossField）
- 规则表 2 个（固定计数、确定性）
- 设计边界 2 个（`downstream_report` 路径保留、合法但错误的值不被规则查出）
- 掩码 9 个（4 组对抗测试 + 分级取最高 + 未知字段默认 L2 + 记录级掩码 + 摘要无原值）
- 主数据 6 个（键/别名解析、别名冲突、幂等、空键、跨表隔离、顺序确定）
- 机构隔离 4 个（单值通过、混合拒绝、推断拒绝、空范围拒绝）
- 质量落库 2 个（Issue 往返幂等、detail 不含敏感原值）
- 血缘 10 个（边方向、传递闭包、引用边开关、环终止、自环忽略、`add_reference` 参数序、节点往返、diff 增删改、相同集为空、新增字段）
- 发布与权限 12 个（状态机穷尽、authorize 三级顺序、角色权限、审计无 value 列、发布同事务 Superseded、门禁拒绝、越权 deny 审计、掩码读取、泄露扫描 0 命中与命中日志、部分唯一索引、撤回）
- 工单 8 个（状态机穷尽、幂等开单、不同键新单、非法迁移、完整闭环、回退 Fixing、下游上报入口、未关闭计数）
- 闭环演示 3 个（v2 发布并关单、两次运行一致、事件覆盖四类契约）

## 阶段 4—6 实现要点（开发 C）

### lineage（T-41 / T-42）

- **方向（INV-10）**：边固定为「被依赖 → 依赖方」；`add_reference(referenced, referencer)` 参数顺序同此。
- **影响分析**：沿正向边 BFS 可达闭包，`BTreeSet` 去重并保证升序；每节点最多入队一次，有环也终止。
  `include_refs` 控制是否同时走引用边（`source:SRC_PRODUCT` → `products`；含引用边 → `products,transactions`）。
- **diff**：双指针归并，输入按 `record_key` 升序，输出 `Added / Removed / Modified`（字段名升序）。
- **固定边表**：`SEED_EDGES` 常量表，`seed_graph()` 构建；`rule:normalize_date` 影响三个数据集。

### publish（T-50 / T-51 / T-52 / T-53）

- **状态机**：`Draft → Published`；`Published → Superseded | Withdrawn`；其余非法（穷尽 match）。
- **权限**：`authorize(scope, dataset)` **先判 Published，再判分级，再判机构**；
  `AccessScope{role, org_scope, max_level}`，`DataRole` 六种角色。
- **审计**：`AuditRecord{correlation_id, actor, action, target, at}`，**无 value 字段**；
  读取先 `authorize`，不通过写 `action="deny"` 审计后返回错误（INV-08）。
- **发布事务**：读报告 → 门禁 → 查现行版本 → 旧版转 Superseded 并写 `superseded_by`
  → 插入新版本 → 写 `dataset_record`（含 `origin_*`）→ 写审计 → 写事件，**全程一个事务**。
- **INV-04**：部分唯一索引 `one_published_per_dataset` 兜底，冲突转 `ConcurrentPublish`。
- **INV-12**：发布前 `check_org_scope` / `infer_org_scope` 校验机构单值。
- **读取**：`read_records` 一律返回 `privacy::mask_record` 掩码值（INV-07）。
- **泄露扫描**：`scan_leaks` 扫审计、事件、日志三处，命中只报位置不回显原值。

### ticket（T-60 / T-61）

- **状态机**：`Open→Triaged→Fixing→Resubmitted→Closed`；`Open→Rejected`；`Fixing→Fixing`；`Resubmitted→Fixing`。
- **幂等开单**：`UNIQUE(dataset_id, version, record_key, field, rule)`（INV-09）；
  命中返回既有 `ticket_id`（`created=false`），不写事件；并发冲突回滚后返回既有工单。
- **修复闭环**：`resolve_ticket` 校验修复批次已发布并写 `IssueResolved`；
  `close_ticket` 校验 `fix_batch` 已发布并写 `resolution` 与 `close_ticket` 审计。
- **事件**：`EventEnvelope{event_id, occurred_at, correlation_id, schema_version, payload}`，
  `schema_version = 1`；五类事件 `DatasetPublished / DatasetSuperseded / DatasetWithdrawn / IssueOpened / IssueResolved`。
- **下游入口**：`open_downstream_report` 走 `quality::downstream_issue`（`rule = "downstream_report"`）。

## 阶段 8 实现要点（开发 D · Web 管理页面，设计文档 v1.1 第 8 章）

### 形态与目录

- 单页应用（SPA），由同一个 Rust 二进制在 `/admin` 下托管静态资源；`axum` 提供 JSON API。
- 目录：`src/web/{mod.rs, auth.rs, dto.rs, routes.rs}` + `web/static/{index.html, style.css, app.js}`。
- 静态资源用 `rust-embed` 打进二进制，保持「单二进制」交付形态。
- 依赖方向：`web → 领域模块`，不产生反向依赖（3.3 节单向无环约束仍成立）。
- 新增迁移 `migrations/002_web.sql`：只补一张 `idempotency_key` 表（Web 入口层的传输幂等），
  不承载业务不变量；`app_user` / `session` 两表已在 `001_init.sql` 中建立。

### 启动

```bash
cargo run -- serve data/p1.db 127.0.0.1:8080
# 打开 http://127.0.0.1:8080/admin
```

首次启动写入 6 个种子账号（幂等）：`admin / owner / engineer / analyst / auditor / compliance`，
口令为「用户名 + 123」。生产化必须替换口令散列（当前为 sha256(salt:password) 的最小实现）。

### 7 个页面（8.2 节）

| # | 页面 | 路由 | 核心内容 |
|---|---|---|---|
| W1 | 总览 | `/admin#/overview` | 各数据集现行版本卡片、待处理工单数、最近 10 条事件 |
| W2 | 批次接入 | `/admin#/batches` | 批次列表、上传 JSONL/CSV 并触发接入、重复批次提示「已存在，未写入」 |
| W3 | 质量报告 | `/admin#/batches/:id/quality` | 通过率、Blocker/Warning 计数、按规则分组的 Issue 表、门禁结论 |
| W4 | 数据集与版本 | `/admin#/datasets/:id` | 版本时间线、当前版本记录预览（掩码）、发布/撤回、版本间 diff |
| W5 | 质量工单 | `/admin#/tickets` | 工单列表与筛选、resolve / close 操作 |
| W6 | 血缘与影响分析 | `/admin#/lineage` | 选节点展示上下游有向图与受影响数据集列表 |
| W7 | 审计日志 | `/admin#/audit` | 按 correlation_id / 操作者 / 动作筛选，无原值列 |

### 15 个接口（8.3 节）

统一前缀 `/api`，返回 `{ "data": …, "error": null }` 或 `{ "data": null, "error": { "code", "message" } }`。
所有写接口要求 `Idempotency-Key` 头。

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

另加 3 个会话接口（T-81）：`POST /api/login`、`POST /api/logout`、`GET /api/me`；
以及 2 个工单状态机驱动接口 `POST /api/tickets/:id/triage`、`POST /api/tickets/:id/fixing`——
8.3 的 15 个接口未列这两个动作，但工单状态机要求 `Open→Triaged→Fixing→Resubmitted→Closed`，
否则 `resolve` 永远不可达；两者只驱动既有 `ticket::triage_ticket` / `ticket::start_fixing`，不新增业务规则。

### 四条红线（8.4 节）

- **W-INV-1 权限判定只在服务端**：`read_records` 与 `publish` 的 `authorize` 在服务端执行，
  越权一律 403 并写 `deny` 审计；前端隐藏按钮只是体验。
- **W-INV-2 浏览器只见掩码**：接口返回前统一过 `privacy::mask_record`；页面不提供「显示原值」开关；
  审计页没有原值列，因为表里就没有那一列。
- **W-INV-3 写操作幂等**：上传 / 发布 / 开单 / 关单都带 `Idempotency-Key`，
  重复提交返回同一结果，不产生第二条记录（`idempotency_key` 表回放首次响应）。
- **W-INV-4 页面不重算业务结论**：通过率、门禁、diff 全部读服务端已落库的结果。

### 验证

- `cargo fmt --check` 通过；`cargo clippy --all-targets -- -D warnings` 零告警。
- `cargo test` 109 passed / 0 failed（上游 106 + web 3 个单测）。
- 端到端走查（`p1 serve` + curl + Playwright）：登录 → 上传 B1 → 发布 v1 → 开单 TK-0001 →
  triage → fixing → 上传修复批次 B3 → 发布 v2（v1 转 Superseded）→ resolve → close →
  diff（P0001 risk_level modified）→ 血缘影响 → 审计按 correlation_id 串联；
  越权（analyst 发布 / 读 L3 / 看审计）均 403 且写 deny 审计；门禁不过返回 409 + Blocker 摘要；
  7 个页面截图逐张检查无截断、无重叠、无未完成加载。

## 第 9 章 · 测试（T-70，设计文档 v1.1 第 10 章 / 第 15 章）

### 目录

```
tests/p1_closed_loop.rs   8 个集成测试（与验收项一一对应）
tests/adversarial.rs      4 组对抗测试（越权 / 跨机构 / 掩码泄露 / 工单重复）
fixtures/                 固定种子数据（products/customers/transactions 的 B1/B2/B3）
fixtures/expected/        冻结基线（baseline.txt、leak_scan_result.txt）
scripts/leak_scan.sh      泄露扫描（INV-07），leaks 必须为 0
TEST_REPORT.md            测试报告（通过/失败项、覆盖的不变量、复现步骤）
DEFECTS.md                缺陷清单（最小复现、期望/实际、指派）
```

### 八个集成测试

| 测试 | 不变量 | 验收项 |
|---|---|---|
| `dirty_batches_report_exactly` | INV-02 | 固定验收集可重复处理，结果确定 |
| `repeated_run_is_deterministic` | 确定性 | 两次独立运行逐字相同 |
| `closed_loop_publishes_v2_and_closes_ticket` | INV-05 | 发现错误→工单→修复→重发 |
| `only_one_published_version_exists` | INV-04 | 单现行版本 |
| `unauthorized_access_is_denied_and_audited` | INV-08 | 越权访问全部拒绝，日志不泄露 |
| `no_sensitive_value_leaks_anywhere` | INV-07 | 无泄露 |
| `duplicate_batch_is_idempotent` | INV-01 | 幂等 |
| `duplicate_ticket_returns_existing_id` | INV-09 | 幂等 |

### 四组对抗测试

- A 越权访问（INV-08）：分级不足 / 机构不匹配 / 未发布版本 / 角色不可发布，拒绝必写 deny 审计。
- B 跨机构混合（INV-12）：org_scope 单值、与源登记不一致、发布前校验、别名冲突。
- C 掩码泄露（INV-06 / INV-07）：等长、按 char 切分、全掩码、端到端读接口、审计/事件/日志扫描。
- D 工单重复（INV-09）：重复开单 3 次返回同一张工单，唯一约束兜底，非法状态迁移被拒。

### 回归基线

`fixtures/expected/baseline.txt` 在 T-02 冻结，`repeated_run_is_deterministic` 逐行比对；
任何变更需走变更评审。当前与设计文档 10.3 的差异见 `DEFECTS.md`（DEFECT-01）。

### 验证

- `cargo fmt --check` 通过；`cargo clippy --all-targets -- -D warnings` 零告警。
- `cargo test` 122 passed / 0 failed（110 单元 + 8 集成 + 4 对抗）。
- 泄露扫描：`bash scripts/leak_scan.sh /tmp/loop.db /tmp/loop.log` → `p1 audit leaks=0`。

### 缺陷修复（2026-12-28，均已回归）

- **DEFECT-01**（Blocker，开发 A）**已修复**：CSV 源清洗后字段全部丢失，transactions/B1 产出 24 个 not_null。
  修复：`ingest_batch` 新增 `csv_header` 列，接入时落库表头；`clean_store::load_raw_records`
  用 `ingest::csv_line_with_header` 重组「表头 + 单行」后再解析；清洗规则链补 `amount` / `fee`
  的 `MoneyToCents`。回归：transactions/B1 = `pass_rate=0.25 blocker=6`（与设计文档 10.3 一致）。
- **DEFECT-02**（Major，开发 A）**已修复**：`p1 demo` 输出打印 `name` 原值，泄露扫描命中 2 处。
  修复：`main.rs::demo()` 打印 `privacy::mask(MaskKind::Name, ...)` 掩码值与 `name_len`。
  回归：`p1 demo` 泄露扫描 `leaks=0`，exit=0。

跨模块契约不自行改动。

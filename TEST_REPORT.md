# P1 测试报告（T-70）· 设计文档 v1.1 第 10 章 / 第 15 章

- 日期：2026-12-28
- 范围：测试设计、8 个集成测试、4 组对抗测试、泄露扫描、回归基线
- 结论：**122 项测试全部通过**（110 单元 + 8 集成 + 4 对抗）；`cargo fmt --check` 通过；
  `cargo clippy --all-targets -- -D warnings` 零告警；泄露扫描 `leaks=0`。
  首轮发现 2 个缺陷（1 Blocker + 1 Major），已由开发 A 修复并回归通过（见第 6 节与第 8 节）。

---

## 1. 测试分层（对应设计文档 10.1）

| 层级 | 位置 | 数量 | 结果 |
|---|---|---|---|
| 单元测试 | `src/**` 的 `#[cfg(test)]` | 110 | 全部通过 |
| 集成测试 | `tests/p1_closed_loop.rs` | 8 | 全部通过 |
| 确定性测试 | `tests/p1_closed_loop.rs::repeated_run_is_deterministic` | 1（含在集成） | 两次独立运行逐字一致 |
| 对抗测试 | `tests/adversarial.rs` | 4 组 | 全部通过 |
| 泄露扫描 | `scripts/leak_scan.sh` | 1 | `leaks=0` |
| 静态检查 | `cargo fmt` / `cargo clippy -D warnings` | — | 零告警 |

## 2. 八个集成测试与验收项对应（对应设计文档 10.2）

| # | 测试 | 验证的不变量 | 对应验收项 | 结果 |
|---|---|---|---|---|
| 1 | `dirty_batches_report_exactly` | INV-02 | 固定验收集可重复处理，结果确定 | 通过 |
| 2 | `repeated_run_is_deterministic` | 确定性 | 两次独立运行逐字相同 | 通过 |
| 3 | `closed_loop_publishes_v2_and_closes_ticket` | INV-05 | 发现错误→工单→修复→重发 | 通过 |
| 4 | `only_one_published_version_exists` | INV-04 | 单现行版本 | 通过 |
| 5 | `unauthorized_access_is_denied_and_audited` | INV-08 | 越权访问全部拒绝，日志不泄露 | 通过 |
| 6 | `no_sensitive_value_leaks_anywhere` | INV-07 | 无泄露 | 通过 |
| 7 | `duplicate_batch_is_idempotent` | INV-01 | 幂等 | 通过 |
| 8 | `duplicate_ticket_returns_existing_id` | INV-09 | 幂等 | 通过 |

## 3. 四组对抗测试（对应设计文档 10.1）

| 组 | 测试 | 覆盖路径 | 不变量 | 结果 |
|---|---|---|---|---|
| A | `a_unauthorized_access_is_denied_and_audited` | 分级不足 / 机构不匹配 / 未发布版本 / 角色不可发布 | INV-08 | 通过 |
| B | `b_cross_org_mixing_is_rejected` | org_scope 单值 / 与源登记不一致 / 发布前校验 / 别名冲突 | INV-12 | 通过 |
| C | `c_masking_never_leaks_raw_values` | 等长掩码 / 按 char 切分 / 全掩码 / 端到端读接口 / 审计事件日志扫描 | INV-06、INV-07 | 通过 |
| D | `d_duplicate_ticket_is_idempotent` | 重复开单 3 次 / 唯一约束 / 非法状态迁移 | INV-09 | 通过 |

## 4. 回归基线（T-02 冻结）

- 种子数据：`fixtures/products_B1.jsonl`、`products_B2.jsonl`、`products_B3.jsonl`、
  `customers_B1.jsonl`、`customers_B2.jsonl`、`transactions_B1.csv`
- 预期输出：`fixtures/expected/baseline.txt`（16 行，与设计文档 v1.1 第 10.3 节逐字一致，逐行比对）
- 泄露扫描结果：`fixtures/expected/leak_scan_result.txt`
- 冻结规则：基线在 T-02 冻结，之后任何变更需走变更评审。
  `repeated_run_is_deterministic` 会逐行比对 `baseline.txt`，不一致即失败。

### 基线变更记录（DEFECT-01 修复后）

| 行 | 变更前（缺陷态） | 变更后（修复后） | 设计文档 10.3 | 原因 |
|---|---|---|---|---|
| transactions/B1 | `pass_rate=0.00 blocker=24` | `pass_rate=0.25 blocker=6` | `pass_rate=0.25 blocker=6` | DEFECT-01 修复：CSV 表头随批次落库，清洗逐行重解析不再丢字段 |

**变更原因**：`clean_store::load_raw_records` 对 CSV 源逐行重解析时丢失表头，
数据行被当成表头，8 条记录全部为空 Record，产出 24 个 `not_null`。
修复后（`ingest_batch.csv_header` + `csv_line_with_header` 重组「表头 + 单行」，
并在清洗规则链中补上 `amount` / `fee` 的 `MoneyToCents`），transactions/B1 的
质检结果回到设计文档 10.3 的固定预期 `pass_rate=0.25 blocker=6`。
本次基线变更仅此 1 行，其余 16 行未变，且与设计文档 10.3 一致
（products/B1、customers/B1、products/B2、customers/B2、products/B3、access、mask、impact、ticket、audit）。

### 基线变更记录（10.3 输出格式对齐）

按设计文档 v1.1 第 10.3 节对齐 `canonical_run` 的输出格式，`baseline.txt` 由 17 行改为 16 行，
与 10.3 逐字一致（`diff` 无差异）：

| 变更 | 变更前 | 变更后 | 原因 |
|---|---|---|---|
| products/B2 | `decision=publishable` + 独立 `p1 publish dataset=products version=1 superseded=-` | `decision=published version=1`（合并为一行） | 10.3 将「可发布」与「已发布版本号」合并在 batch 行 |
| customers/B2 | `decision=publishable` + 独立 `p1 publish dataset=customers version=1 superseded=-` | `decision=published version=1`（合并为一行） | 同上 |
| products/B3 | `decision=publishable` + 独立 `p1 publish dataset=products version=2 superseded=1` | `decision=published version=2 superseded=1`（合并为一行） | 同上 |
| access | 无 | 新增 `p1 access role=analyst dataset=customers level=L3 decision=denied reason=classification_exceeded` 与 `p1 access role=compliance dataset=customers level=L4 decision=allowed` | 10.3 含两行访问判定（INV-08） |

实现：`tests/p1_closed_loop.rs` 新增 `published_line()`（合并 publish 行，`superseded` 仅在存在旧版本时输出）
与 `access_line()`（调用 `publish::authorize` 对 customers 当前版本判定）；`report_line()` 保持不变，
`dirty_batches_report_exactly` 的断言不受影响。数值（records / pass_rate / blocker / warning）未变。

## 5. 泄露扫描

```
$ bash scripts/leak_scan.sh /tmp/loop.db /tmp/loop.log
p1 audit leaks=0 sensitive_values=2
exit=0
```

正向对照（把原值写进日志）能检出：`p1 audit leaks=1`，`exit=1`。
`p1 demo` 的 CLI 输出在 DEFECT-02 修复后为 `p1 audit leaks=0 sensitive_values=4`，`exit=0`
（`main.rs::demo()` 改为打印 `privacy::mask(MaskKind::Name, ...)` 掩码值与 `name_len`）。

## 6. 缺陷（均已修复并回归）

见 `DEFECTS.md`：
- **DEFECT-01**（Blocker，开发 A）：CSV 源清洗后字段全部丢失，transactions/B1 产出 24 个 not_null。
  **已修复**：`ingest_batch` 新增 `csv_header` 列，接入时落库表头；`clean_store::load_raw_records`
  用 `ingest::csv_line_with_header` 重组「表头 + 单行」后再解析；清洗规则链补 `amount` / `fee`
  的 `MoneyToCents`。回归：transactions/B1 = `pass_rate=0.25 blocker=6`。
- **DEFECT-02**（Major，开发 A）：`p1 demo` 输出打印 `name` 原值，泄露扫描命中 2 处。
  **已修复**：`main.rs::demo()` 打印 `privacy::mask(MaskKind::Name, ...)` 掩码值与 `name_len`。
  回归：`p1 demo` 泄露扫描 `leaks=0`，`exit=0`。

## 7. 缺陷修复回归（2026-12-28）

| 检查 | 结果 |
|---|---|
| `cargo fmt --check` | 通过 |
| `cargo clippy --all-targets -- -D warnings` | 零告警 |
| `cargo test` | 122 passed / 0 failed（110 单元 + 8 集成 + 4 对抗） |
| `p1 demo` 泄露扫描 | `p1 audit leaks=0 sensitive_values=4`，exit=0 |
| `p1 loop` 泄露扫描 | `p1 audit leaks=0 sensitive_values=2`，exit=0 |
| 基线 | `fixtures/expected/baseline.txt` 第 3 行更新为 `pass_rate=0.25 blocker=6` |

## 8. 复现步骤

```bash
cd p1-data-governance
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test                      # 122 passed
cargo test --test p1_closed_loop   # 8 passed
cargo test --test adversarial      # 4 passed

# 泄露扫描
cargo run -- loop /tmp/loop.db > /tmp/loop.log
bash scripts/leak_scan.sh /tmp/loop.db /tmp/loop.log
```

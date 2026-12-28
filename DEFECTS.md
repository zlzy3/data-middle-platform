# P1 缺陷清单（测试 / QA 提出）

> 只提缺陷与验证结论，不修改业务代码。每条给出最小复现、期望行为、实际行为、指派对象。

---

## DEFECT-01 · CSV 数据源清洗后字段全部丢失（Blocker）· **已修复（2026-12-28）**

- **指派**：开发 A（接入与清洗）
- **影响不变量**：INV-11（可回溯）、验收项「固定验收集可重复处理，结果确定」
- **最小复现**：
  1. `fixtures/transactions_B1.csv`（表头 `txn_id,customer_id,amount,currency,fee`，8 行数据）
  2. `ingest::ingest(pool, "transactions/B1", "SRC_TRANSACTION", raw, None)`
  3. `clean_store::clean_batch(pool, "transactions/B1", &plan())`
  4. `quality::check(&clean_records, &quality::rules_for("transactions"), &CheckContext::new("txn_id"))`
- **期望行为**（设计文档 10.3 固定预期）：
  `p1 batch=transactions/B1 records=8 pass_rate=0.25 blocker=6 warning=0 decision=rejected`
- **实际行为**：
  `p1 batch=transactions/B1 records=8 pass_rate=0.00 blocker=24 warning=0 decision=rejected`
  24 条全部是 `not_null`（txn_id / customer_id / amount 各 8 条），说明清洗后每条记录都是空 Record。
- **根因定位**：`clean_store::load_raw_records` 对 `raw_record.raw` 逐行调用
  `ingest::parse_source(spec, &raw)`。CSV 源在 `ingest` 时已把表头行剥离，`raw_record.raw`
  只存数据行（`rec.iter().join(",")`，无表头）；逐行重解析时 `parse_csv` 把该数据行当作表头，
  于是 `headers = ["T000001","C0001","100.00","CNY","1.00"]`，数据行数为 0，返回空 Record。
- **建议修复方向**：`raw_record` 对 CSV 源应存原始整行（含表头上下文），或 `load_raw_records`
  对 CSV 源按「表头 + 单行」重组后再解析；也可在 `ingest_batch` 上存表头。
- **测试现状**：`tests/p1_closed_loop.rs::dirty_batches_report_exactly` 与
  `fixtures/expected/baseline.txt` 当前按**实际值**（blocker=24）冻结，并在断言处标注本缺陷。
  修复后需走基线变更评审，把该行改回设计文档的 `pass_rate=0.25 blocker=6`。

---

## DEFECT-02 · `p1 demo` CLI 输出打印敏感原值（Major）· **已修复（2026-12-28）**

- **指派**：开发 A（接入与清洗，`src/main.rs`）
- **影响不变量**：INV-07（审计、事件、日志中敏感原值出现次数为 0）
- **最小复现**：
  ```
  cargo run -- demo /tmp/scan.db > /tmp/demo.log
  bash scripts/leak_scan.sh /tmp/scan.db /tmp/demo.log
  ```
- **期望行为**：`p1 audit leaks=0`，退出码 0。
- **实际行为**：`p1 audit leaks=2 sensitive_values=4`，命中
  `log:/tmp/demo.log#5`、`log:/tmp/demo.log#6`，退出码 1。
  对应输出为 `p1 clean_record line=1 id=P0001 name=甲 ...`——`name` 是 L3 敏感字段，
  `main.rs::demo()` 直接打印了原值。
- **说明**：完整闭环路径 `p1 loop` 不打印记录内容，扫描结果为 `leaks=0`（通过）。
  本缺陷仅限 `demo` 子命令的演示输出。
- **建议修复方向**：`demo()` 打印 `name` 时改用 `privacy::mask(MaskKind::Name, ...)`，
  或只打印 `name_len`。

---

## 观察项（非缺陷，供评审确认）

- **OBS-01**：`quality::rule_table()` 中 `customers` 的 `ForeignKey::blocker("id", "customers")`
  在 `CheckContext::new("id")`（无 master 索引）时不产生 Issue。设计文档 10.3 的
  customers/B1 固定预期为 blocker=2，与当前实现一致，故按基线冻结；若后续接入主数据索引，
  该规则会额外产出 Issue，需同步更新基线。
- **OBS-02**：`transactions` 的 `CrossField(fee_le_amount)` 在 `amount`/`fee` 为 `Missing`
  时返回 true（不判违规），由 `NotNull` 负责。与设计一致。

---

## 修复记录（开发 A，2026-12-28）

### DEFECT-01 修复

- **根因**：`raw_record.raw` 对 CSV 源只存数据行（表头在接入时已剥离），
  `clean_store::load_raw_records` 逐行调用 `parse_source` 时把数据行当表头。
- **修复**：
  1. `migrations/001_init.sql`：`ingest_batch` 新增 `csv_header TEXT` 列（JSONL 源为 NULL）。
  2. `src/ingest.rs`：新增 `csv_header_of` / `csv_line_with_header`；`ingest()` 对 CSV 源
     把表头随批次落库；`IngestBatch` 增加 `csv_header` 字段，查询语句同步带上该列。
  3. `src/clean_store.rs`：`load_raw_records` 对 CSV 源用「表头 + 单行」重组后再解析。
  4. 清洗规则链（`tests/p1_closed_loop.rs`、`src/closed_loop.rs`、`src/main.rs`、
     `src/web/routes.rs`、`src/clean_store.rs` 单测、`tests/adversarial.rs`）补上
     `amount` / `fee` 的 `MoneyToCents`，使金额按「分」参与 `Range` / `CrossField` 判定。
- **回归**：`transactions/B1` = `records=8 pass_rate=0.25 blocker=6 warning=0 decision=rejected`，
  与设计文档 10.3 一致；`fixtures/expected/baseline.txt` 第 3 行已同步更新。

### DEFECT-02 修复

- **修复**：`src/main.rs::demo()` 打印 `name` 时改用 `privacy::mask(MaskKind::Name, ...)`，
  并输出 `name_len`（字符数），不再打印原值。
- **回归**：`cargo run -- demo /tmp/scan.db > /tmp/demo.log` 后
  `bash scripts/leak_scan.sh /tmp/scan.db /tmp/demo.log` → `p1 audit leaks=0 sensitive_values=4`，exit=0。

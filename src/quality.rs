//! quality · 质量规则、评分与门禁（T-30 / T-31 / T-33）
//!
//! 职责：六类规则产出 `Issue`；`QualityReport` 计算通过率与门禁。
//! 规则：`NotNull`、`Unique`、`InSet`、`Range`、`Pattern`、`ForeignKey`、`CrossField`。
//! 门禁：`publishable() = records > 0 && blocker == 0`；`pass_rate` 分母为 0 时定义为 1.0。
//! 确定性：`Unique` 用排序而非哈希表（O(n log n) 换输出顺序可复现）；
//! `issues_by_rule()` 用 `BTreeMap` 累加，天然按规则名升序。
//!
//! 设计边界（必须保留）：质量规则只能判断「值是否合法」，不能判断「值是否正确」。
//! 固定验收集里 P0001 的风险等级录成 R2（应为 R3）是合法枚举，任何规则都查不出来——
//! 只能由下游工单发现。因此下游工单入口与人工验收是系统的一部分，
//! 必须保留 `rule = "downstream_report"` 这条路径（见 [`downstream_issue`]）。

use std::collections::{BTreeMap, BTreeSet};

use crate::master::MasterIndex;
use crate::record::{Record, Value};

// ---------------------------------------------------------------------------
// 严重级与 Issue
// ---------------------------------------------------------------------------

/// 严重级。`Blocker` 阻断发布，`Warning` 只提示。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Warning,
    Blocker,
}

impl Severity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Severity::Warning => "warning",
            Severity::Blocker => "blocker",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "warning" => Some(Severity::Warning),
            "blocker" => Some(Severity::Blocker),
            _ => None,
        }
    }
}

/// 一条质量 Issue。`detail` 只记类型与掩码值，不得含敏感原值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub line_no: i64,
    pub rule: String,
    pub field: String,
    /// 记录主键值（用于工单幂等键与定位）。
    pub key: String,
    pub severity: Severity,
    pub detail: String,
}

/// 下游工单上报的规则名。**不是可选路径**：规则查不出「值是否正确」，
/// 只能由下游应用发现后走这条路径开单。
pub const DOWNSTREAM_REPORT_RULE: &str = "downstream_report";

/// 由下游上报构造 Issue（`rule = "downstream_report"`）。
///
/// 严重级由上报方给出——下游发现的是「值不正确」，不是「值不合法」，
/// 规则表里没有这条规则，因此不能从规则表推导严重级。
pub fn downstream_issue(
    line_no: i64,
    field: &str,
    key: &str,
    severity: Severity,
    detail: &str,
) -> Issue {
    Issue {
        line_no,
        rule: DOWNSTREAM_REPORT_RULE.to_string(),
        field: field.to_string(),
        key: key.to_string(),
        severity,
        detail: detail.to_string(),
    }
}

// ---------------------------------------------------------------------------
// 规则契约
// ---------------------------------------------------------------------------

/// 规则检查上下文：主数据索引（ForeignKey 用）+ 主键字段名。
pub struct CheckContext<'a> {
    pub master: Option<&'a MasterIndex>,
    /// 记录主键字段名（如 `id` / `txn_id`），用于填充 `Issue.key`。
    pub key_field: &'a str,
}

impl<'a> CheckContext<'a> {
    pub fn new(key_field: &'a str) -> Self {
        Self {
            master: None,
            key_field,
        }
    }

    pub fn with_master(mut self, master: &'a MasterIndex) -> Self {
        self.master = Some(master);
        self
    }
}

/// 质量规则契约。`check` 接收整批记录（按行号升序），返回本规则产出的 Issue。
pub trait QualityRule: Send + Sync {
    fn name(&self) -> &'static str;
    fn severity(&self) -> Severity;
    fn check(&self, records: &[(i64, Record)], ctx: &CheckContext<'_>) -> Vec<Issue>;
}

fn key_of(rec: &Record, ctx: &CheckContext<'_>) -> String {
    match rec.get(ctx.key_field) {
        Value::Text(s) => s.clone(),
        Value::Int(i) => i.to_string(),
        Value::Missing => String::new(),
        other => other.to_string(),
    }
}

fn issue(
    line_no: i64,
    rule: &str,
    field: &str,
    key: String,
    severity: Severity,
    detail: String,
) -> Issue {
    Issue {
        line_no,
        rule: rule.to_string(),
        field: field.to_string(),
        key,
        severity,
        detail,
    }
}

// ---------------------------------------------------------------------------
// 六类规则（T-31）
// ---------------------------------------------------------------------------

/// NotNull：字段不得为 `Missing`，也不得为空串。
pub struct NotNull {
    pub field: &'static str,
    pub severity: Severity,
}

impl NotNull {
    pub fn blocker(field: &'static str) -> Self {
        Self {
            field,
            severity: Severity::Blocker,
        }
    }

    pub fn warning(field: &'static str) -> Self {
        Self {
            field,
            severity: Severity::Warning,
        }
    }
}

impl QualityRule for NotNull {
    fn name(&self) -> &'static str {
        "not_null"
    }

    fn severity(&self) -> Severity {
        self.severity
    }

    fn check(&self, records: &[(i64, Record)], ctx: &CheckContext<'_>) -> Vec<Issue> {
        let mut out = Vec::new();
        for (line_no, rec) in records {
            let v = rec.get(self.field);
            let bad = match v {
                Value::Missing => true,
                Value::Text(s) => s.trim().is_empty(),
                _ => false,
            };
            if bad {
                out.push(issue(
                    *line_no,
                    self.name(),
                    self.field,
                    key_of(rec, ctx),
                    self.severity,
                    format!("字段缺失或为空（{}）", v.type_name()),
                ));
            }
        }
        out
    }
}

/// Unique：字段值在批内唯一。
///
/// 确定性：先按 (值, 行号) 排序再扫描，O(n log n)，输出顺序可复现；
/// 不使用哈希表决定顺序。空值不参与唯一性判定（由 NotNull 负责）。
pub struct Unique {
    pub field: &'static str,
    pub severity: Severity,
}

impl Unique {
    pub fn blocker(field: &'static str) -> Self {
        Self {
            field,
            severity: Severity::Blocker,
        }
    }
}

impl QualityRule for Unique {
    fn name(&self) -> &'static str {
        "unique"
    }

    fn severity(&self) -> Severity {
        self.severity
    }

    fn check(&self, records: &[(i64, Record)], ctx: &CheckContext<'_>) -> Vec<Issue> {
        // (值, 行号, 主键) —— 排序后同值相邻
        let mut pairs: Vec<(String, i64, String)> = Vec::new();
        for (line_no, rec) in records {
            let v = rec.get(self.field);
            let s = match v {
                Value::Missing => continue,
                Value::Text(s) if s.trim().is_empty() => continue,
                other => other.to_string(),
            };
            pairs.push((s, *line_no, key_of(rec, ctx)));
        }
        pairs.sort();

        let mut out = Vec::new();
        let mut i = 0;
        while i < pairs.len() {
            let mut j = i + 1;
            while j < pairs.len() && pairs[j].0 == pairs[i].0 {
                j += 1;
            }
            if j - i > 1 {
                // 首次出现保留，其余行报重复
                for (_, line_no, key) in &pairs[i + 1..j] {
                    out.push(issue(
                        *line_no,
                        self.name(),
                        self.field,
                        key.clone(),
                        self.severity,
                        format!("字段值重复（共 {} 条）", j - i),
                    ));
                }
            }
            i = j;
        }
        out.sort_by_key(|x| x.line_no);
        out
    }
}

/// InSet：字段值必须落在允许集合内。
pub struct InSet {
    pub field: &'static str,
    pub allowed: &'static [&'static str],
    pub severity: Severity,
}

impl InSet {
    pub fn blocker(field: &'static str, allowed: &'static [&'static str]) -> Self {
        Self {
            field,
            allowed,
            severity: Severity::Blocker,
        }
    }
}

impl QualityRule for InSet {
    fn name(&self) -> &'static str {
        "in_set"
    }

    fn severity(&self) -> Severity {
        self.severity
    }

    fn check(&self, records: &[(i64, Record)], ctx: &CheckContext<'_>) -> Vec<Issue> {
        let mut out = Vec::new();
        for (line_no, rec) in records {
            let v = rec.get(self.field);
            let ok = match v {
                Value::Missing => true, // 缺失由 NotNull 负责
                Value::Text(s) => self.allowed.contains(&s.as_str()),
                _ => false,
            };
            if !ok {
                out.push(issue(
                    *line_no,
                    self.name(),
                    self.field,
                    key_of(rec, ctx),
                    self.severity,
                    format!("值不在允许集合内（{}）", v.type_name()),
                ));
            }
        }
        out
    }
}

/// Range：数值区间（闭区间）。`Money` 按「分」比较，`Int` 按整数比较。
pub struct Range {
    pub field: &'static str,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub severity: Severity,
}

impl Range {
    pub fn blocker(field: &'static str, min: Option<i64>, max: Option<i64>) -> Self {
        Self {
            field,
            min,
            max,
            severity: Severity::Blocker,
        }
    }
}

impl QualityRule for Range {
    fn name(&self) -> &'static str {
        "range"
    }

    fn severity(&self) -> Severity {
        self.severity
    }

    fn check(&self, records: &[(i64, Record)], ctx: &CheckContext<'_>) -> Vec<Issue> {
        let mut out = Vec::new();
        for (line_no, rec) in records {
            let n = match rec.get(self.field) {
                Value::Missing => continue, // 缺失由 NotNull 负责
                Value::Int(i) => *i,
                Value::Money(c) => *c,
                _ => {
                    out.push(issue(
                        *line_no,
                        self.name(),
                        self.field,
                        key_of(rec, ctx),
                        self.severity,
                        "字段类型不是数值".to_string(),
                    ));
                    continue;
                }
            };
            let below = self.min.map(|m| n < m).unwrap_or(false);
            let above = self.max.map(|m| n > m).unwrap_or(false);
            if below || above {
                out.push(issue(
                    *line_no,
                    self.name(),
                    self.field,
                    key_of(rec, ctx),
                    self.severity,
                    format!("数值超出区间 [{:?}, {:?}]", self.min, self.max),
                ));
            }
        }
        out
    }
}

/// Pattern：字段值必须匹配正则。
pub struct Pattern {
    pub field: &'static str,
    pub regex: &'static str,
    pub severity: Severity,
}

impl Pattern {
    pub fn blocker(field: &'static str, regex: &'static str) -> Self {
        Self {
            field,
            regex,
            severity: Severity::Blocker,
        }
    }

    pub fn warning(field: &'static str, regex: &'static str) -> Self {
        Self {
            field,
            regex,
            severity: Severity::Warning,
        }
    }
}

impl QualityRule for Pattern {
    fn name(&self) -> &'static str {
        "pattern"
    }

    fn severity(&self) -> Severity {
        self.severity
    }

    fn check(&self, records: &[(i64, Record)], ctx: &CheckContext<'_>) -> Vec<Issue> {
        let re = regex::Regex::new(self.regex).expect("规则表内的正则必须合法");
        let mut out = Vec::new();
        for (line_no, rec) in records {
            let v = rec.get(self.field);
            let ok = match v {
                Value::Missing => true, // 缺失由 NotNull 负责
                Value::Text(s) => re.is_match(s),
                _ => false,
            };
            if !ok {
                out.push(issue(
                    *line_no,
                    self.name(),
                    self.field,
                    key_of(rec, ctx),
                    self.severity,
                    format!("值不匹配模式（{}）", v.type_name()),
                ));
            }
        }
        out
    }
}

/// ForeignKey：字段值必须能在主数据索引中解析到权威键。
///
/// 主数据索引缺失时（`ctx.master == None`）不判违规——引用完整性针对主数据，
/// 不是针对已发布版本；没有索引就没有判断依据。
pub struct ForeignKey {
    pub field: &'static str,
    /// 主数据表名（`products` / `customers`）。
    pub master: &'static str,
    pub severity: Severity,
}

impl ForeignKey {
    pub fn blocker(field: &'static str, master: &'static str) -> Self {
        Self {
            field,
            master,
            severity: Severity::Blocker,
        }
    }
}

impl QualityRule for ForeignKey {
    fn name(&self) -> &'static str {
        "foreign_key"
    }

    fn severity(&self) -> Severity {
        self.severity
    }

    fn check(&self, records: &[(i64, Record)], ctx: &CheckContext<'_>) -> Vec<Issue> {
        let Some(master) = ctx.master else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (line_no, rec) in records {
            let v = rec.get(self.field);
            let raw = match v {
                Value::Missing => continue, // 缺失由 NotNull 负责
                Value::Text(s) if s.trim().is_empty() => continue,
                other => other.to_string(),
            };
            if master.resolve_in(self.master, &raw).is_none() {
                out.push(issue(
                    *line_no,
                    self.name(),
                    self.field,
                    key_of(rec, ctx),
                    self.severity,
                    format!("主数据 {} 中不存在该引用", self.master),
                ));
            }
        }
        out
    }
}

/// CrossField：跨字段一致性。用谓词表达，谓词返回 `true` 表示通过。
pub struct CrossField {
    pub name: &'static str,
    pub fields: &'static [&'static str],
    pub predicate: fn(&Record) -> bool,
    pub severity: Severity,
}

impl CrossField {
    pub fn blocker(
        name: &'static str,
        fields: &'static [&'static str],
        predicate: fn(&Record) -> bool,
    ) -> Self {
        Self {
            name,
            fields,
            predicate,
            severity: Severity::Blocker,
        }
    }
}

impl QualityRule for CrossField {
    fn name(&self) -> &'static str {
        self.name
    }

    fn severity(&self) -> Severity {
        self.severity
    }

    fn check(&self, records: &[(i64, Record)], ctx: &CheckContext<'_>) -> Vec<Issue> {
        let mut out = Vec::new();
        for (line_no, rec) in records {
            if !(self.predicate)(rec) {
                out.push(issue(
                    *line_no,
                    self.name(),
                    self.fields.first().copied().unwrap_or(""),
                    key_of(rec, ctx),
                    self.severity,
                    format!("跨字段约束不满足：{}", self.fields.join(",")),
                ));
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// 检查入口
// ---------------------------------------------------------------------------

/// 对整批记录执行规则集，返回按 (行号, 规则, 字段) 升序的 Issue 列表。
pub fn check(
    records: &[(i64, Record)],
    rules: &[Box<dyn QualityRule>],
    ctx: &CheckContext<'_>,
) -> Vec<Issue> {
    let mut out = Vec::new();
    for rule in rules {
        out.extend(rule.check(records, ctx));
    }
    out.sort_by(|a, b| (a.line_no, &a.rule, &a.field).cmp(&(b.line_no, &b.rule, &b.field)));
    out
}

// ---------------------------------------------------------------------------
// 报告与门禁（T-30）
// ---------------------------------------------------------------------------

/// 质量报告：通过率、Blocker/Warning 计数、按规则分组的 Issue、门禁结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityReport {
    pub batch_id: String,
    pub records: usize,
    pub issues: Vec<Issue>,
}

impl QualityReport {
    pub fn build(batch_id: impl Into<String>, records: usize, issues: Vec<Issue>) -> Self {
        Self {
            batch_id: batch_id.into(),
            records,
            issues,
        }
    }

    pub fn blocker_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| i.severity == Severity::Blocker)
            .count()
    }

    pub fn warning_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| i.severity == Severity::Warning)
            .count()
    }

    /// 通过率 = 无 Blocker 的记录数 / 记录数；分母为 0 时定义为 1.0。
    pub fn pass_rate(&self) -> f64 {
        if self.records == 0 {
            return 1.0;
        }
        let mut bad_lines: BTreeSet<i64> = BTreeSet::new();
        for i in &self.issues {
            if i.severity == Severity::Blocker {
                bad_lines.insert(i.line_no);
            }
        }
        let passed = self.records.saturating_sub(bad_lines.len());
        passed as f64 / self.records as f64
    }

    /// 门禁：`records > 0 && blocker == 0`。
    pub fn publishable(&self) -> bool {
        self.records > 0 && self.blocker_count() == 0
    }

    /// 按规则名分组（BTreeMap 天然升序）。
    pub fn issues_by_rule(&self) -> BTreeMap<&str, Vec<&Issue>> {
        let mut out: BTreeMap<&str, Vec<&Issue>> = BTreeMap::new();
        for i in &self.issues {
            out.entry(i.rule.as_str()).or_default().push(i);
        }
        out
    }

    /// 按严重级分组计数。
    pub fn counts(&self) -> (usize, usize) {
        (self.blocker_count(), self.warning_count())
    }
}

// ---------------------------------------------------------------------------
// 规则表常量（T-33）
// ---------------------------------------------------------------------------

/// 规则表条目：规则 + 严重级 + 所属数据集。
///
/// 固定常量表，不在运行时生成。与固定验收集基线对齐：
/// products 6 条 Blocker + 1 条 Warning；customers 8 条 Blocker + 1 条 Warning；
/// transactions 9 条 Blocker。
pub struct RuleSpec {
    pub dataset: &'static str,
    pub rule: Box<dyn QualityRule>,
}

impl RuleSpec {
    fn new(dataset: &'static str, rule: impl QualityRule + 'static) -> Self {
        Self {
            dataset,
            rule: Box::new(rule),
        }
    }
}

/// 允许的枚举集合（常量）。
pub const CATEGORIES: &[&str] = &["fund", "bond", "stock", "deposit"];
pub const GENDERS: &[&str] = &["male", "female"];
pub const CURRENCIES: &[&str] = &["CNY", "USD", "HKD"];

/// 手机号：11 位，1 开头，第二位 3—9。
pub const MOBILE_PATTERN: &str = r"^1[3-9]\d{9}$";
/// 交易号：T + 6 位数字。
pub const TXN_ID_PATTERN: &str = r"^T\d{6}$";
/// 名称：1—50 个中英文/数字/常见标点。
pub const NAME_PATTERN: &str = r"^[\u4e00-\u9fa5A-Za-z0-9（）()·\-\s]{1,50}$";

/// 交易跨字段约束：手续费不得高于交易金额。
fn fee_not_above_amount(rec: &Record) -> bool {
    match (rec.get("amount"), rec.get("fee")) {
        (Value::Money(a), Value::Money(f)) => f <= a,
        _ => true, // 缺失或类型不符由 NotNull / Range 负责
    }
}

/// 固定规则表（T-33）。按数据集分组，组内顺序即执行顺序。
pub fn rule_table() -> Vec<RuleSpec> {
    use Severity::Warning;
    vec![
        // ---- products：6 Blocker + 1 Warning ----
        RuleSpec::new("products", NotNull::blocker("id")),
        RuleSpec::new("products", NotNull::blocker("name")),
        RuleSpec::new("products", NotNull::blocker("price")),
        RuleSpec::new("products", Unique::blocker("id")),
        RuleSpec::new("products", InSet::blocker("category", CATEGORIES)),
        RuleSpec::new("products", Range::blocker("price", Some(0), None)),
        RuleSpec::new(
            "products",
            Pattern {
                field: "name",
                regex: NAME_PATTERN,
                severity: Warning,
            },
        ),
        // ---- customers：8 Blocker + 1 Warning ----
        RuleSpec::new("customers", NotNull::blocker("id")),
        RuleSpec::new("customers", NotNull::blocker("name")),
        RuleSpec::new("customers", NotNull::blocker("mobile")),
        RuleSpec::new("customers", Unique::blocker("id")),
        RuleSpec::new("customers", Unique::blocker("mobile")),
        RuleSpec::new("customers", InSet::blocker("gender", GENDERS)),
        RuleSpec::new("customers", Pattern::blocker("mobile", MOBILE_PATTERN)),
        RuleSpec::new("customers", ForeignKey::blocker("id", "customers")),
        RuleSpec::new(
            "customers",
            Pattern {
                field: "name",
                regex: NAME_PATTERN,
                severity: Warning,
            },
        ),
        // ---- transactions：9 Blocker ----
        RuleSpec::new("transactions", NotNull::blocker("txn_id")),
        RuleSpec::new("transactions", NotNull::blocker("customer_id")),
        RuleSpec::new("transactions", NotNull::blocker("amount")),
        RuleSpec::new("transactions", Unique::blocker("txn_id")),
        RuleSpec::new("transactions", InSet::blocker("currency", CURRENCIES)),
        RuleSpec::new("transactions", Range::blocker("amount", Some(1), None)),
        RuleSpec::new("transactions", Pattern::blocker("txn_id", TXN_ID_PATTERN)),
        RuleSpec::new(
            "transactions",
            ForeignKey::blocker("customer_id", "customers"),
        ),
        RuleSpec::new(
            "transactions",
            CrossField::blocker("fee_le_amount", &["amount", "fee"], fee_not_above_amount),
        ),
    ]
}

/// 取某数据集的规则集（保持规则表顺序）。
pub fn rules_for(dataset: &str) -> Vec<Box<dyn QualityRule>> {
    rule_table()
        .into_iter()
        .filter(|s| s.dataset == dataset)
        .map(|s| s.rule)
        .collect()
}

/// 规则表统计：(blocker 规则数, warning 规则数)。
pub fn rule_table_counts(dataset: &str) -> (usize, usize) {
    let mut b = 0;
    let mut w = 0;
    for s in rule_table().into_iter().filter(|s| s.dataset == dataset) {
        match s.rule.severity() {
            Severity::Blocker => b += 1,
            Severity::Warning => w += 1,
        }
    }
    (b, w)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::master::{MasterEntry, MasterIndex};

    fn rec(pairs: &[(&str, Value)]) -> Record {
        let mut r = Record::new();
        for (k, v) in pairs {
            r.set(*k, v.clone());
        }
        r
    }

    fn ctx() -> CheckContext<'static> {
        CheckContext::new("id")
    }

    // ---- T-30 报告与门禁 ----

    #[test]
    fn gate_requires_records_and_zero_blockers() {
        let r = QualityReport::build("b", 4, vec![]);
        assert!(r.publishable());
        assert_eq!(r.pass_rate(), 1.0);

        let r = QualityReport::build("b", 0, vec![]);
        assert!(!r.publishable(), "records == 0 不得发布");
        assert_eq!(r.pass_rate(), 1.0, "分母为 0 时通过率定义为 1.0");

        let r = QualityReport::build(
            "b",
            4,
            vec![issue(
                1,
                "not_null",
                "price",
                "P1".into(),
                Severity::Blocker,
                "x".into(),
            )],
        );
        assert!(!r.publishable());
        assert_eq!(r.pass_rate(), 0.75);
    }

    #[test]
    fn warning_does_not_block_publish() {
        let r = QualityReport::build(
            "b",
            4,
            vec![issue(
                1,
                "pattern",
                "name",
                "P1".into(),
                Severity::Warning,
                "x".into(),
            )],
        );
        assert!(r.publishable());
        assert_eq!(r.blocker_count(), 0);
        assert_eq!(r.warning_count(), 1);
        assert_eq!(r.pass_rate(), 1.0);
    }

    #[test]
    fn issues_by_rule_is_sorted_by_rule_name() {
        let r = QualityReport::build(
            "b",
            2,
            vec![
                issue(
                    1,
                    "unique",
                    "id",
                    "P1".into(),
                    Severity::Blocker,
                    "x".into(),
                ),
                issue(
                    1,
                    "not_null",
                    "price",
                    "P1".into(),
                    Severity::Blocker,
                    "x".into(),
                ),
                issue(
                    2,
                    "not_null",
                    "name",
                    "P2".into(),
                    Severity::Blocker,
                    "x".into(),
                ),
            ],
        );
        let keys: Vec<&str> = r.issues_by_rule().keys().copied().collect();
        assert_eq!(keys, vec!["not_null", "unique"]);
        assert_eq!(r.issues_by_rule()["not_null"].len(), 2);
    }

    // ---- T-31 六类规则 ----

    #[test]
    fn not_null_flags_missing_and_empty() {
        let recs = vec![
            (
                1,
                rec(&[("id", Value::text("P1")), ("price", Value::Money(100))]),
            ),
            (
                2,
                rec(&[("id", Value::text("P2")), ("price", Value::Missing)]),
            ),
            (
                3,
                rec(&[("id", Value::text("P3")), ("price", Value::text("  "))]),
            ),
        ];
        let out = NotNull::blocker("price").check(&recs, &ctx());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].line_no, 2);
        assert_eq!(out[1].line_no, 3);
        assert_eq!(out[0].severity, Severity::Blocker);
    }

    #[test]
    fn unique_uses_sort_and_reports_later_duplicates() {
        let recs = vec![
            (1, rec(&[("id", Value::text("P1"))])),
            (2, rec(&[("id", Value::text("P2"))])),
            (3, rec(&[("id", Value::text("P1"))])),
            (4, rec(&[("id", Value::text("P1"))])),
        ];
        let out = Unique::blocker("id").check(&recs, &ctx());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].line_no, 3);
        assert_eq!(out[1].line_no, 4);
        // 输出按行号升序，可复现
        assert!(out.windows(2).all(|w| w[0].line_no <= w[1].line_no));
    }

    #[test]
    fn unique_ignores_missing_values() {
        let recs = vec![
            (1, rec(&[("id", Value::Missing)])),
            (2, rec(&[("id", Value::Missing)])),
        ];
        assert!(Unique::blocker("id").check(&recs, &ctx()).is_empty());
    }

    #[test]
    fn in_set_flags_values_outside_allowed() {
        let recs = vec![
            (
                1,
                rec(&[("id", Value::text("P1")), ("category", Value::text("fund"))]),
            ),
            (
                2,
                rec(&[
                    ("id", Value::text("P2")),
                    ("category", Value::text("crypto")),
                ]),
            ),
        ];
        let out = InSet::blocker("category", CATEGORIES).check(&recs, &ctx());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line_no, 2);
    }

    #[test]
    fn range_checks_money_in_cents() {
        let recs = vec![
            (
                1,
                rec(&[("id", Value::text("P1")), ("price", Value::Money(0))]),
            ),
            (
                2,
                rec(&[("id", Value::text("P2")), ("price", Value::Money(-1))]),
            ),
            (
                3,
                rec(&[("id", Value::text("P3")), ("price", Value::Money(1999))]),
            ),
        ];
        let out = Range::blocker("price", Some(0), None).check(&recs, &ctx());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line_no, 2);
    }

    #[test]
    fn pattern_checks_mobile_and_txn_id() {
        let recs = vec![
            (
                1,
                rec(&[
                    ("id", Value::text("C1")),
                    ("mobile", Value::text("13800000001")),
                ]),
            ),
            (
                2,
                rec(&[
                    ("id", Value::text("C2")),
                    ("mobile", Value::text("1380000000")),
                ]),
            ),
            (
                3,
                rec(&[
                    ("id", Value::text("C3")),
                    ("mobile", Value::text("23800000001")),
                ]),
            ),
        ];
        let out = Pattern::blocker("mobile", MOBILE_PATTERN).check(&recs, &ctx());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].line_no, 2);
        assert_eq!(out[1].line_no, 3);
    }

    #[test]
    fn foreign_key_uses_master_index() {
        let master = MasterIndex::build([
            MasterEntry::new("customers", "C0001", ["C-1"]),
            MasterEntry::new("customers", "C0002", Vec::<String>::new()),
        ])
        .unwrap();
        let recs = vec![
            (
                1,
                rec(&[
                    ("id", Value::text("T1")),
                    ("customer_id", Value::text("C0001")),
                ]),
            ),
            (
                2,
                rec(&[
                    ("id", Value::text("T2")),
                    ("customer_id", Value::text("C-1")),
                ]),
            ),
            (
                3,
                rec(&[
                    ("id", Value::text("T3")),
                    ("customer_id", Value::text("C9999")),
                ]),
            ),
        ];
        let c = CheckContext::new("id").with_master(&master);
        let out = ForeignKey::blocker("customer_id", "customers").check(&recs, &c);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line_no, 3);
        // 无主数据索引时不判违规
        assert!(ForeignKey::blocker("customer_id", "customers")
            .check(&recs, &ctx())
            .is_empty());
    }

    #[test]
    fn cross_field_checks_fee_not_above_amount() {
        let recs = vec![
            (
                1,
                rec(&[
                    ("id", Value::text("T1")),
                    ("amount", Value::Money(10000)),
                    ("fee", Value::Money(100)),
                ]),
            ),
            (
                2,
                rec(&[
                    ("id", Value::text("T2")),
                    ("amount", Value::Money(10000)),
                    ("fee", Value::Money(20000)),
                ]),
            ),
        ];
        let out = CrossField::blocker("fee_le_amount", &["amount", "fee"], fee_not_above_amount)
            .check(&recs, &ctx());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].line_no, 2);
        assert_eq!(out[0].rule, "fee_le_amount");
    }

    // ---- T-33 规则表 ----

    #[test]
    fn rule_table_matches_fixed_counts() {
        assert_eq!(rule_table_counts("products"), (6, 1));
        assert_eq!(rule_table_counts("customers"), (8, 1));
        assert_eq!(rule_table_counts("transactions"), (9, 0));
    }

    #[test]
    fn rule_table_is_deterministic() {
        let a: Vec<String> = rule_table()
            .iter()
            .map(|s| {
                format!(
                    "{}:{}:{}",
                    s.dataset,
                    s.rule.name(),
                    s.rule.severity().as_str()
                )
            })
            .collect();
        let b: Vec<String> = rule_table()
            .iter()
            .map(|s| {
                format!(
                    "{}:{}:{}",
                    s.dataset,
                    s.rule.name(),
                    s.rule.severity().as_str()
                )
            })
            .collect();
        assert_eq!(a, b);
        assert_eq!(a.len(), 7 + 9 + 9);
    }

    // ---- 设计边界：downstream_report 路径必须保留 ----

    #[test]
    fn downstream_report_path_is_preserved() {
        let i = downstream_issue(
            1,
            "risk_level",
            "P0001",
            Severity::Blocker,
            "下游发现应为 R3",
        );
        assert_eq!(i.rule, "downstream_report");
        assert_eq!(i.field, "risk_level");
        assert_eq!(i.key, "P0001");
        assert_eq!(i.severity, Severity::Blocker);
        // 规则表里没有这条规则——它只能由下游工单产生
        assert!(!rule_table()
            .iter()
            .any(|s| s.rule.name() == "downstream_report"));
    }

    #[test]
    fn legal_but_wrong_value_passes_all_rules() {
        // P0001 的 risk_level 录成 R2（应为 R3）是合法枚举，任何规则都查不出来
        let recs = vec![(
            1,
            rec(&[
                ("id", Value::text("P0001")),
                ("name", Value::text("稳健债券A")),
                ("price", Value::Money(10000)),
                ("category", Value::text("fund")),
                ("risk_level", Value::text("R2")),
            ]),
        )];
        let rules = rules_for("products");
        let issues = check(&recs, &rules, &ctx());
        assert!(issues.is_empty(), "合法但错误的值不应被规则查出");
    }
}

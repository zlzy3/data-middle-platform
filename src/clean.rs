//! clean · 清洗规则链（T-21 / T-22）
//!
//! 职责：按声明顺序执行字段规则，产出 `CleanFlag`（字段级血缘）。
//! 不变量：INV-03 幂等 `clean(clean(x)) == clean(x)`；标记顺序与规则顺序一致；
//! `Value::Date` / `Value::Money` 原样返回。
//! 失败语义：规则失败不 panic、不中断整批——字段置 `Missing` 并记标记，由质量规则判严重级。

use std::collections::BTreeMap;

use chrono::NaiveDate;

use crate::record::{Record, Value};

/// 清洗错误。只记类型，不携带原值（错误信息不得含敏感原值）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CleanError {
    #[error("日期格式无法识别")]
    BadDate,
    #[error("金额格式无法识别")]
    BadMoney,
}

/// 字段级清洗标记（字段级血缘）。detail 只记 before/after 的类型与掩码值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanFlag {
    pub field: String,
    pub rule: String,
    pub detail: String,
}

/// 字段规则契约（架构负责人签名版本，不自行改签名）。
pub trait FieldRule: Send + Sync {
    /// 规则名，写入 clean_flag.rule 与血缘节点 `rule:<name>`。
    fn name(&self) -> &'static str;

    /// 对单个字段值应用规则。返回新值；失败返回 CleanError（调用方置 Missing）。
    fn apply(&self, value: &Value) -> Result<Value, CleanError>;
}

// ---------------------------------------------------------------------------
// 五条基础规则（T-22）
// ---------------------------------------------------------------------------

/// TrimText：去除首尾空白，含全角空格 U+3000。
pub struct TrimText;

impl FieldRule for TrimText {
    fn name(&self) -> &'static str {
        "trim_text"
    }

    fn apply(&self, value: &Value) -> Result<Value, CleanError> {
        match value {
            Value::Text(s) => {
                let trimmed = s.trim_matches(|c: char| c.is_whitespace() || c == '\u{3000}');
                Ok(Value::Text(trimmed.to_string()))
            }
            other => Ok(other.clone()),
        }
    }
}

/// EmptyToMissing：空串（含仅空白）→ Missing。Missing 与空串语义不同。
pub struct EmptyToMissing;

impl FieldRule for EmptyToMissing {
    fn name(&self) -> &'static str {
        "empty_to_missing"
    }

    fn apply(&self, value: &Value) -> Result<Value, CleanError> {
        match value {
            Value::Text(s) if s.trim().is_empty() => Ok(Value::Missing),
            other => Ok(other.clone()),
        }
    }
}

/// NormalizeDate：三种格式 → `Value::Date`。
/// 支持 `YYYY-MM-DD`、`YYYY/MM/DD`、`YYYYMMDD`。`Value::Date` 原样返回。
pub struct NormalizeDate;

impl FieldRule for NormalizeDate {
    fn name(&self) -> &'static str {
        "normalize_date"
    }

    fn apply(&self, value: &Value) -> Result<Value, CleanError> {
        match value {
            Value::Date(_) => Ok(value.clone()),
            Value::Text(s) => {
                let s = s.trim();
                let parsed = NaiveDate::parse_from_str(s, "%Y-%m-%d")
                    .or_else(|_| NaiveDate::parse_from_str(s, "%Y/%m/%d"))
                    .or_else(|_| NaiveDate::parse_from_str(s, "%Y%m%d"));
                match parsed {
                    Ok(d) => Ok(Value::Date(d)),
                    Err(_) => Err(CleanError::BadDate),
                }
            }
            Value::Missing => Ok(Value::Missing),
            _ => Err(CleanError::BadDate),
        }
    }
}

/// MoneyToCents：字符串金额 → `Value::Money(i64)`，单位「分」，全程无浮点。
/// 支持可选负号、整数段、可选 1—2 位小数；超过 2 位小数视为非法。
/// `Value::Money` 原样返回。
pub struct MoneyToCents;

impl FieldRule for MoneyToCents {
    fn name(&self) -> &'static str {
        "money_to_cents"
    }

    fn apply(&self, value: &Value) -> Result<Value, CleanError> {
        match value {
            Value::Money(_) => Ok(value.clone()),
            Value::Text(s) => parse_money_cents(s.trim()).map(Value::Money),
            Value::Missing => Ok(Value::Missing),
            other => Ok(other.clone()),
        }
    }
}

/// 字符串 → 分。纯字符串拆分，不经过 f64。
pub fn parse_money_cents(s: &str) -> Result<i64, CleanError> {
    if s.is_empty() {
        return Err(CleanError::BadMoney);
    }
    let (neg, body) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    if body.is_empty() {
        return Err(CleanError::BadMoney);
    }
    let mut parts = body.split('.');
    let int_part = parts.next().unwrap_or("");
    let frac_part = parts.next();
    if parts.next().is_some() {
        return Err(CleanError::BadMoney);
    }
    if int_part.is_empty() || !int_part.chars().all(|c| c.is_ascii_digit()) {
        return Err(CleanError::BadMoney);
    }
    let frac = match frac_part {
        None => "",
        Some(f) => {
            if f.is_empty() || f.len() > 2 || !f.chars().all(|c| c.is_ascii_digit()) {
                return Err(CleanError::BadMoney);
            }
            f
        }
    };
    let int_val: i64 = int_part.parse().map_err(|_| CleanError::BadMoney)?;
    let frac_val: i64 = match frac.len() {
        0 => 0,
        1 => frac.parse::<i64>().map_err(|_| CleanError::BadMoney)? * 10,
        2 => frac.parse::<i64>().map_err(|_| CleanError::BadMoney)?,
        _ => return Err(CleanError::BadMoney),
    };
    let cents = int_val
        .checked_mul(100)
        .and_then(|v| v.checked_add(frac_val))
        .ok_or(CleanError::BadMoney)?;
    Ok(if neg { -cents } else { cents })
}

/// DigitsOnly：只保留 ASCII 数字（手机号、证件号、卡号等）。
pub struct DigitsOnly;

impl FieldRule for DigitsOnly {
    fn name(&self) -> &'static str {
        "digits_only"
    }

    fn apply(&self, value: &Value) -> Result<Value, CleanError> {
        match value {
            Value::Text(s) => Ok(Value::Text(
                s.chars().filter(|c| c.is_ascii_digit()).collect(),
            )),
            other => Ok(other.clone()),
        }
    }
}

/// MapEnum：按映射表归一化枚举值；不命中时原样返回，交给质量规则 `InSet` 判违规。
pub struct MapEnum {
    mapping: BTreeMap<String, String>,
}

impl MapEnum {
    pub fn new(pairs: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>) -> Self {
        Self {
            mapping: pairs
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        }
    }
}

impl FieldRule for MapEnum {
    fn name(&self) -> &'static str {
        "map_enum"
    }

    fn apply(&self, value: &Value) -> Result<Value, CleanError> {
        match value {
            Value::Text(s) => Ok(Value::Text(
                self.mapping.get(s).cloned().unwrap_or_else(|| s.clone()),
            )),
            other => Ok(other.clone()),
        }
    }
}

// ---------------------------------------------------------------------------
// 规则链（T-21）
// ---------------------------------------------------------------------------

/// 规则链中的一步：字段 + 规则。`steps` 是有序 `Vec`，不用 HashMap 决定顺序。
pub struct Step {
    pub field: String,
    pub rule: Box<dyn FieldRule>,
}

/// 清洗计划：按声明顺序遍历 `steps`。
#[derive(Default)]
pub struct CleanPlan {
    steps: Vec<Step>,
}

impl CleanPlan {
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加一步（链式声明，顺序即执行顺序）。
    pub fn on(mut self, field: impl Into<String>, rule: impl FieldRule + 'static) -> Self {
        self.steps.push(Step {
            field: field.into(),
            rule: Box::new(rule),
        });
        self
    }

    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// 对单条记录应用规则链，返回清洗后的记录与按规则顺序排列的标记。
    ///
    /// 规则失败不 panic、不中断：字段置 `Missing` 并记标记。
    pub fn apply(&self, record: &Record) -> (Record, Vec<CleanFlag>) {
        let mut out = record.clone();
        let mut flags = Vec::new();
        for step in &self.steps {
            let before = out.get(&step.field).clone();
            let after = match step.rule.apply(&before) {
                Ok(v) => v,
                Err(_) => Value::Missing,
            };
            if after != before {
                flags.push(CleanFlag {
                    field: step.field.clone(),
                    rule: step.rule.name().to_string(),
                    detail: format!("{}->{}", before.type_name(), after.type_name()),
                });
                out.set(step.field.clone(), after);
            }
        }
        (out, flags)
    }

    /// 对整批记录应用规则链（逐条，保持输入顺序）。
    pub fn apply_all(&self, records: &[Record]) -> Vec<(Record, Vec<CleanFlag>)> {
        records.iter().map(|r| self.apply(r)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(pairs: &[(&str, Value)]) -> Record {
        let mut r = Record::new();
        for (k, v) in pairs {
            r.set(*k, v.clone());
        }
        r
    }

    // ---- T-22 五条规则 ----

    #[test]
    fn trim_text_handles_fullwidth_space() {
        let r = TrimText;
        assert_eq!(
            r.apply(&Value::Text("\u{3000} 甲 \t".into())).unwrap(),
            Value::Text("甲".into())
        );
        assert_eq!(r.apply(&Value::Int(1)).unwrap(), Value::Int(1));
    }

    #[test]
    fn empty_to_missing_distinguishes_empty_and_missing() {
        let r = EmptyToMissing;
        assert_eq!(r.apply(&Value::Text("".into())).unwrap(), Value::Missing);
        assert_eq!(r.apply(&Value::Text("  ".into())).unwrap(), Value::Missing);
        assert_eq!(r.apply(&Value::Missing).unwrap(), Value::Missing);
        assert_eq!(
            r.apply(&Value::Text("x".into())).unwrap(),
            Value::Text("x".into())
        );
    }

    #[test]
    fn normalize_date_accepts_three_formats() {
        let r = NormalizeDate;
        let want = Value::Date(NaiveDate::from_ymd_opt(2026, 12, 28).unwrap());
        for s in ["2026-12-28", "2026/12/28", "20261228"] {
            assert_eq!(r.apply(&Value::Text(s.into())).unwrap(), want, "format {s}");
        }
    }

    #[test]
    fn normalize_date_rejects_bad_date_and_passes_date_through() {
        let r = NormalizeDate;
        assert_eq!(
            r.apply(&Value::Text("2026-13-40".into())),
            Err(CleanError::BadDate)
        );
        let d = Value::Date(NaiveDate::from_ymd_opt(2026, 1, 2).unwrap());
        assert_eq!(r.apply(&d).unwrap(), d);
    }

    #[test]
    fn money_to_cents_never_uses_float() {
        let r = MoneyToCents;
        assert_eq!(
            r.apply(&Value::Text("19.99".into())).unwrap(),
            Value::Money(1999)
        );
        assert_eq!(
            r.apply(&Value::Text("0.1".into())).unwrap(),
            Value::Money(10)
        );
        assert_eq!(
            r.apply(&Value::Text("0.2".into())).unwrap(),
            Value::Money(20)
        );
        assert_eq!(
            r.apply(&Value::Text("100".into())).unwrap(),
            Value::Money(10000)
        );
        assert_eq!(
            r.apply(&Value::Text("-3.5".into())).unwrap(),
            Value::Money(-350)
        );
        assert_eq!(
            r.apply(&Value::Text("1.234".into())),
            Err(CleanError::BadMoney)
        );
        assert_eq!(
            r.apply(&Value::Text("abc".into())),
            Err(CleanError::BadMoney)
        );
        assert_eq!(r.apply(&Value::Money(5)).unwrap(), Value::Money(5));
    }

    #[test]
    fn digits_only_strips_non_digits() {
        let r = DigitsOnly;
        assert_eq!(
            r.apply(&Value::Text("138-0000-0001".into())).unwrap(),
            Value::Text("13800000001".into())
        );
        assert_eq!(r.apply(&Value::Int(7)).unwrap(), Value::Int(7));
    }

    #[test]
    fn map_enum_maps_known_and_passes_unknown() {
        let r = MapEnum::new([("M", "male"), ("F", "female")]);
        assert_eq!(
            r.apply(&Value::Text("M".into())).unwrap(),
            Value::Text("male".into())
        );
        assert_eq!(
            r.apply(&Value::Text("R9".into())).unwrap(),
            Value::Text("R9".into())
        );
    }

    // ---- T-21 规则链 ----

    #[test]
    fn plan_runs_in_declared_order() {
        let plan = CleanPlan::new()
            .on("name", TrimText)
            .on("name", EmptyToMissing)
            .on("date", NormalizeDate)
            .on("price", MoneyToCents);
        let input = rec(&[
            ("name", Value::Text("  甲  ".into())),
            ("date", Value::Text("2026/12/28".into())),
            ("price", Value::Text("19.99".into())),
        ]);
        let (out, flags) = plan.apply(&input);
        assert_eq!(out.text("name"), Some("甲"));
        assert_eq!(
            out.get("date"),
            &Value::Date(NaiveDate::from_ymd_opt(2026, 12, 28).unwrap())
        );
        assert_eq!(out.get("price"), &Value::Money(1999));
        let rules: Vec<&str> = flags.iter().map(|f| f.rule.as_str()).collect();
        assert_eq!(rules, vec!["trim_text", "normalize_date", "money_to_cents"]);
    }

    #[test]
    fn rule_failure_sets_missing_and_does_not_panic() {
        let plan = CleanPlan::new()
            .on("date", NormalizeDate)
            .on("price", MoneyToCents);
        let input = rec(&[
            ("date", Value::Text("not-a-date".into())),
            ("price", Value::Text("1.234".into())),
        ]);
        let (out, flags) = plan.apply(&input);
        assert_eq!(out.get("date"), &Value::Missing);
        assert_eq!(out.get("price"), &Value::Missing);
        assert_eq!(flags.len(), 2);
        assert_eq!(flags[0].detail, "text->missing");
    }

    #[test]
    fn clean_is_idempotent() {
        let plan = CleanPlan::new()
            .on("name", TrimText)
            .on("name", EmptyToMissing)
            .on("date", NormalizeDate)
            .on("price", MoneyToCents)
            .on("mobile", DigitsOnly)
            .on("gender", MapEnum::new([("M", "male"), ("F", "female")]));
        let input = rec(&[
            ("name", Value::Text("\u{3000}甲 ".into())),
            ("date", Value::Text("20261228".into())),
            ("price", Value::Text("19.99".into())),
            ("mobile", Value::Text("138-0000-0001".into())),
            ("gender", Value::Text("M".into())),
        ]);
        let (once, flags1) = plan.apply(&input);
        let (twice, flags2) = plan.apply(&once);
        assert_eq!(once, twice);
        assert!(!flags1.is_empty());
        assert!(flags2.is_empty(), "第二次清洗不应再产生标记: {flags2:?}");
    }

    #[test]
    fn clean_is_idempotent_on_dirty_input() {
        let plan = CleanPlan::new()
            .on("date", NormalizeDate)
            .on("price", MoneyToCents)
            .on("name", TrimText)
            .on("name", EmptyToMissing);
        let input = rec(&[
            ("date", Value::Text("bad".into())),
            ("price", Value::Text("x".into())),
            ("name", Value::Text("   ".into())),
        ]);
        let (once, _) = plan.apply(&input);
        let (twice, flags2) = plan.apply(&once);
        assert_eq!(once, twice);
        assert!(flags2.is_empty());
    }

    #[test]
    fn flags_follow_rule_order_not_field_order() {
        let plan = CleanPlan::new().on("z", TrimText).on("a", TrimText);
        let input = rec(&[
            ("a", Value::Text(" x ".into())),
            ("z", Value::Text(" y ".into())),
        ]);
        let (_, flags) = plan.apply(&input);
        assert_eq!(flags[0].field, "z");
        assert_eq!(flags[1].field, "a");
    }

    #[test]
    fn apply_all_preserves_input_order() {
        let plan = CleanPlan::new().on("name", TrimText);
        let inputs = vec![
            rec(&[("name", Value::Text(" a ".into()))]),
            rec(&[("name", Value::Text(" b ".into()))]),
        ];
        let out = plan.apply_all(&inputs);
        assert_eq!(out[0].0.text("name"), Some("a"));
        assert_eq!(out[1].0.text("name"), Some("b"));
    }
}

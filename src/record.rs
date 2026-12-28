//! record · 通用记录模型（T-20）
//!
//! 职责：用 `BTreeMap<String, Value>` 承载异构记录，规则只认字段名。
//! 不变量：字段顺序确定（BTreeMap）；`Money` 永远是「分」的 i64；`Missing` 与空串语义不同。

use std::collections::BTreeMap;
use std::fmt;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

/// 字段值。`Missing` 表示「字段缺失」，与 `Text("")` 语义不同。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub enum Value {
    Text(String),
    Int(i64),
    /// 金额，单位「分」。全项目禁止用浮点表示金额。
    Money(i64),
    Date(NaiveDate),
    Missing,
}

impl Value {
    pub fn text(s: impl Into<String>) -> Self {
        Value::Text(s.into())
    }

    pub fn is_missing(&self) -> bool {
        matches!(self, Value::Missing)
    }

    /// 取文本视图；非文本返回 None。
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Value::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// 取金额（分）；仅 `Money` 返回 Some。
    pub fn as_money(&self) -> Option<i64> {
        match self {
            Value::Money(c) => Some(*c),
            _ => None,
        }
    }

    pub fn as_date(&self) -> Option<NaiveDate> {
        match self {
            Value::Date(d) => Some(*d),
            _ => None,
        }
    }

    /// 类型名，用于清洗标记的 detail（只记类型，不记原值）。
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Text(_) => "text",
            Value::Int(_) => "int",
            Value::Money(_) => "money",
            Value::Date(_) => "date",
            Value::Missing => "missing",
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Text(s) => write!(f, "{s}"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Money(c) => write!(f, "{c}"),
            Value::Date(d) => write!(f, "{}", d.format("%Y-%m-%d")),
            Value::Missing => write!(f, "<missing>"),
        }
    }
}

/// 缺失值的静态占位，`Record::get` 在字段不存在时返回它。
pub static MISSING: Value = Value::Missing;

/// 通用记录：字段名 → 值，字段顺序由 BTreeMap 保证确定。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    fields: BTreeMap<String, Value>,
}

impl Record {
    pub fn new() -> Self {
        Self::default()
    }

    /// 缺失返回静态 `MISSING`。
    pub fn get(&self, field: &str) -> &Value {
        self.fields.get(field).unwrap_or(&MISSING)
    }

    /// 文本视图：字段缺失或非文本返回 None。
    pub fn text(&self, field: &str) -> Option<&str> {
        self.get(field).as_text()
    }

    pub fn set(&mut self, field: impl Into<String>, value: Value) {
        self.fields.insert(field.into(), value);
    }

    pub fn remove(&mut self, field: &str) -> Option<Value> {
        self.fields.remove(field)
    }

    pub fn contains(&self, field: &str) -> bool {
        self.fields.contains_key(field)
    }

    pub fn len(&self) -> usize {
        self.fields.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// 按字段名升序迭代（BTreeMap 天然有序）。
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.fields.iter()
    }

    pub fn fields(&self) -> &BTreeMap<String, Value> {
        &self.fields
    }

    /// 从 JSON 对象构造：字符串 → Text，整数 → Int，null → Missing，其余按文本。
    pub fn from_json_object(obj: &serde_json::Map<String, serde_json::Value>) -> Self {
        let mut rec = Record::new();
        for (k, v) in obj {
            let val = match v {
                serde_json::Value::Null => Value::Missing,
                serde_json::Value::String(s) => Value::Text(s.clone()),
                serde_json::Value::Number(n) => match n.as_i64() {
                    Some(i) => Value::Int(i),
                    None => Value::Text(n.to_string()),
                },
                serde_json::Value::Bool(b) => Value::Text(b.to_string()),
                other => Value::Text(other.to_string()),
            };
            rec.set(k.clone(), val);
        }
        rec
    }

    /// 序列化为 JSON 文本（字段序由 BTreeMap 保证）。
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("Record 序列化不会失败")
    }

    pub fn from_json(s: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_is_not_empty_string() {
        let mut r = Record::new();
        r.set("a", Value::Text(String::new()));
        assert!(!r.get("a").is_missing());
        assert!(r.get("b").is_missing());
        assert_eq!(r.get("b"), &Value::Missing);
        assert_eq!(r.text("b"), None);
        assert_eq!(r.text("a"), Some(""));
    }

    #[test]
    fn field_order_is_deterministic() {
        let mut r = Record::new();
        r.set("z", Value::Int(1));
        r.set("a", Value::Int(2));
        r.set("m", Value::Int(3));
        let keys: Vec<&str> = r.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, vec!["a", "m", "z"]);
        assert_eq!(r.to_json(), r.to_json());
    }

    #[test]
    fn money_is_cents_i64() {
        let mut r = Record::new();
        r.set("price", Value::Money(1999));
        assert_eq!(r.get("price").as_money(), Some(1999));
        assert_eq!(r.get("price").type_name(), "money");
    }

    #[test]
    fn json_roundtrip_preserves_types() {
        let mut r = Record::new();
        r.set("name", Value::Text("测试".into()));
        r.set("price", Value::Money(12345));
        r.set("n", Value::Int(7));
        r.set(
            "d",
            Value::Date(NaiveDate::from_ymd_opt(2026, 12, 28).unwrap()),
        );
        r.set("x", Value::Missing);
        let back = Record::from_json(&r.to_json()).unwrap();
        assert_eq!(r, back);
    }

    #[test]
    fn default_record_is_empty() {
        let r = Record::default();
        assert!(r.is_empty());
        assert_eq!(r.len(), 0);
    }
}

//! privacy · 敏感识别、分级与等长掩码（T-32）
//!
//! 职责：字段级分级 L1—L4；等长掩码；数据集级取最高。
//! 不变量（INV-06）：掩码等长；中间段全 `*`；长度 ≤ head+tail 时全掩码；**按 char 而非字节切分**。
//! 使用点：日志、错误信息、事件载荷、审计记录、导出文件——五处必须掩码。
//!
//! 设计边界：本模块只做「表示层脱敏」，不改变业务含义，也不做「申请查看原值」的审批流。

use std::collections::BTreeMap;

use crate::record::{Record, Value};

// ---------------------------------------------------------------------------
// 分级（L1—L4）
// ---------------------------------------------------------------------------

/// 字段级分级。`Ord` 派生保证 L1 < L2 < L3 < L4，数据集级取 `max` 即可。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Classification {
    L1Public,
    L2Internal,
    L3Confidential,
    L4Restricted,
}

impl Classification {
    pub fn as_str(&self) -> &'static str {
        match self {
            Classification::L1Public => "L1",
            Classification::L2Internal => "L2",
            Classification::L3Confidential => "L3",
            Classification::L4Restricted => "L4",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "L1" => Some(Classification::L1Public),
            "L2" => Some(Classification::L2Internal),
            "L3" => Some(Classification::L3Confidential),
            "L4" => Some(Classification::L4Restricted),
            _ => None,
        }
    }

    /// 数据集级分级：取字段最高级。
    pub fn max_of<'a>(levels: impl IntoIterator<Item = &'a Classification>) -> Classification {
        levels
            .into_iter()
            .copied()
            .max()
            .unwrap_or(Classification::L1Public)
    }
}

/// 字段 → 分级 的固定表（常量表，不在运行时生成）。
/// 未登记的字段按 L2Internal 处理（保守默认，不因未知字段降级）。
pub const FIELD_CLASSIFICATION: &[(&str, Classification)] = &[
    // L4：可直接识别个人身份、可被用于盗刷
    ("id_card", Classification::L4Restricted),
    ("bank_card", Classification::L4Restricted),
    // L3：可识别到个人
    ("mobile", Classification::L3Confidential),
    ("name", Classification::L3Confidential),
    ("birth_date", Classification::L3Confidential),
    ("address", Classification::L3Confidential),
    // L2：内部业务数据
    ("amount", Classification::L2Internal),
    ("price", Classification::L2Internal),
    ("customer_id", Classification::L2Internal),
    ("product_id", Classification::L2Internal),
    ("txn_id", Classification::L2Internal),
    ("age", Classification::L2Internal),
    // L1：公开维度
    ("category", Classification::L1Public),
    ("currency", Classification::L1Public),
    ("risk_level", Classification::L1Public),
    ("gender", Classification::L1Public),
];

/// 字段分级；未登记字段返回 L2Internal。
pub fn classify_field(field: &str) -> Classification {
    FIELD_CLASSIFICATION
        .iter()
        .find(|(f, _)| *f == field)
        .map(|(_, c)| *c)
        .unwrap_or(Classification::L2Internal)
}

/// 数据集级分级：对记录中出现的所有字段取最高级。
pub fn dataset_classification(records: &[Record]) -> Classification {
    let mut max = Classification::L1Public;
    for rec in records {
        for (field, _) in rec.iter() {
            let c = classify_field(field);
            if c > max {
                max = c;
            }
        }
    }
    max
}

// ---------------------------------------------------------------------------
// 掩码
// ---------------------------------------------------------------------------

/// 掩码类型。`None` 表示该字段不掩码（L1 公开维度）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskKind {
    None,
    Phone,
    IdCard,
    BankCard,
    Name,
}

/// 字段 → 掩码类型 的固定表。
pub const FIELD_MASK: &[(&str, MaskKind)] = &[
    ("mobile", MaskKind::Phone),
    ("id_card", MaskKind::IdCard),
    ("bank_card", MaskKind::BankCard),
    ("name", MaskKind::Name),
];

/// 字段对应的掩码类型；未登记字段返回 `MaskKind::None`。
pub fn mask_kind_for_field(field: &str) -> MaskKind {
    FIELD_MASK
        .iter()
        .find(|(f, _)| *f == field)
        .map(|(_, k)| *k)
        .unwrap_or(MaskKind::None)
}

/// 等长掩码：保留首 `head` 个字符与尾 `tail` 个字符，中间全部替换为 `*`。
///
/// - **按 char 切分**，不按字节：中文姓名不会被截断，长度不泄露。
/// - 字符数 ≤ `head + tail` 时全掩码（不保留任何原字符）。
/// - 输出字符数恒等于输入字符数（INV-06）。
pub fn keep_edges(raw: &str, head: usize, tail: usize) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let n = chars.len();
    if n == 0 {
        return String::new();
    }
    if n <= head + tail {
        return "*".repeat(n);
    }
    let mut out = String::with_capacity(raw.len());
    out.extend(&chars[..head]);
    out.push_str(&"*".repeat(n - head - tail));
    out.extend(&chars[n - tail..]);
    out
}

/// 按类型掩码。输出与输入**等长**（按 char 计）。
///
/// | 类型 | 保留 | 示例 |
/// |---|---|---|
/// | Phone | 前 3 后 4 | `138****0001` |
/// | IdCard | 前 6 后 4 | `110101********1234` |
/// | BankCard | 前 4 后 4 | `6222********1234` |
/// | Name | 前 1 | `张*` / `欧***` |
/// | None | 原样 | — |
pub fn mask(kind: MaskKind, raw: &str) -> String {
    match kind {
        MaskKind::None => raw.to_string(),
        MaskKind::Phone => keep_edges(raw, 3, 4),
        MaskKind::IdCard => keep_edges(raw, 6, 4),
        MaskKind::BankCard => keep_edges(raw, 4, 4),
        MaskKind::Name => keep_edges(raw, 1, 0),
    }
}

/// 对 `Value` 掩码：仅 `Text` 参与，其余类型原样返回。
pub fn mask_value(kind: MaskKind, value: &Value) -> Value {
    match value {
        Value::Text(s) => Value::Text(mask(kind, s)),
        other => other.clone(),
    }
}

/// 按字段表对整条记录掩码（导出文件 / 浏览器展示用）。
pub fn mask_record(record: &Record) -> Record {
    let mut out = Record::new();
    for (field, value) in record.iter() {
        let kind = mask_kind_for_field(field);
        out.set(field.clone(), mask_value(kind, value));
    }
    out
}

/// 按显式字段表掩码（调用方指定哪些字段按什么类型掩码）。
pub fn mask_fields(record: &Record, fields: &[(&str, MaskKind)]) -> Record {
    let mut out = record.clone();
    for (field, kind) in fields {
        if let Some(v) = record.fields().get(*field) {
            out.set(*field, mask_value(*kind, v));
        }
    }
    out
}

/// 掩码后的字段摘要，用于日志/错误信息：`field=***` 形式，不含原值。
pub fn masked_summary(record: &Record) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (field, value) in record.iter() {
        let kind = mask_kind_for_field(field);
        let shown = match value {
            Value::Text(s) => mask(kind, s),
            other => other.to_string(),
        };
        out.insert(field.clone(), shown);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- 4 组对抗测试（T-32） ----

    #[test]
    fn mask_is_equal_length_for_phone_and_id_card() {
        let phone = "13800000001";
        let m = mask(MaskKind::Phone, phone);
        assert_eq!(m, "138****0001");
        assert_eq!(m.chars().count(), phone.chars().count());

        let id = "110101199001011234";
        let m = mask(MaskKind::IdCard, id);
        assert_eq!(m, "110101********1234");
        assert_eq!(m.chars().count(), id.chars().count());
    }

    #[test]
    fn mask_never_leaks_length_for_short_values() {
        // 长度 ≤ head+tail 时全掩码，不保留任何原字符
        assert_eq!(keep_edges("1234567", 3, 4), "*******");
        // 8 > 3+4：只掩中间 1 位，首尾保留
        assert_eq!(keep_edges("12345678", 3, 4), "123*5678");
        assert_eq!(keep_edges("", 3, 4), "");
        // 边界：恰好等于 head+tail
        assert_eq!(keep_edges("1234567", 3, 4).chars().count(), 7);
    }

    #[test]
    fn mask_splits_by_char_not_byte_for_chinese_names() {
        // 中文姓名：按 char 切分，不按字节（否则会截断成乱码）
        assert_eq!(mask(MaskKind::Name, "张三"), "张*");
        assert_eq!(mask(MaskKind::Name, "欧阳娜娜"), "欧***");
        assert_eq!(mask(MaskKind::Name, "李"), "*");
        // 等长（按 char）
        for name in ["张三", "欧阳娜娜", "李", "司马相如"] {
            assert_eq!(
                mask(MaskKind::Name, name).chars().count(),
                name.chars().count(),
                "name={name}"
            );
        }
        // 掩码结果必须是合法 UTF-8 且不含原字符（除首字）
        let m = mask(MaskKind::Name, "欧阳娜娜");
        assert!(m.starts_with('欧'));
        assert!(!m.contains('阳'));
    }

    #[test]
    fn mask_keeps_middle_fully_starred_and_never_contains_raw_middle() {
        let raw = "6222021234567890123";
        let m = mask(MaskKind::BankCard, raw);
        assert_eq!(m.chars().count(), raw.chars().count());
        let stars = m.chars().filter(|c| *c == '*').count();
        assert_eq!(stars, raw.chars().count() - 8);
        // 中间段不含任何原字符
        let mid: String = m.chars().skip(4).take(raw.chars().count() - 8).collect();
        assert!(mid.chars().all(|c| c == '*'));
    }

    #[test]
    fn mask_none_returns_raw() {
        assert_eq!(mask(MaskKind::None, "deposit"), "deposit");
    }

    #[test]
    fn classification_takes_max_over_fields() {
        let mut r = Record::new();
        r.set("category", Value::text("fund"));
        r.set("mobile", Value::text("13800000001"));
        assert_eq!(
            dataset_classification(&[r.clone()]),
            Classification::L3Confidential
        );

        r.set("id_card", Value::text("110101199001011234"));
        assert_eq!(dataset_classification(&[r]), Classification::L4Restricted);
    }

    #[test]
    fn unknown_field_defaults_to_l2() {
        assert_eq!(classify_field("some_new_field"), Classification::L2Internal);
        assert_eq!(classify_field("id_card"), Classification::L4Restricted);
    }

    #[test]
    fn mask_record_masks_only_sensitive_fields() {
        let mut r = Record::new();
        r.set("name", Value::text("张三"));
        r.set("mobile", Value::text("13800000001"));
        r.set("category", Value::text("fund"));
        r.set("price", Value::Money(10000));
        let m = mask_record(&r);
        assert_eq!(m.text("name"), Some("张*"));
        assert_eq!(m.text("mobile"), Some("138****0001"));
        assert_eq!(m.text("category"), Some("fund"));
        assert_eq!(m.get("price").as_money(), Some(10000));
    }

    #[test]
    fn masked_summary_has_no_raw_values() {
        let mut r = Record::new();
        r.set("mobile", Value::text("13800000001"));
        r.set("id_card", Value::text("110101199001011234"));
        let s = masked_summary(&r);
        assert_eq!(s.get("mobile").map(String::as_str), Some("138****0001"));
        assert_eq!(
            s.get("id_card").map(String::as_str),
            Some("110101********1234")
        );
        let joined = s.values().cloned().collect::<Vec<_>>().join(",");
        assert!(!joined.contains("13800000001"));
        assert!(!joined.contains("110101199001011234"));
    }
}

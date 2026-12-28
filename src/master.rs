//! master · 主数据权威键与别名（T-40）
//!
//! 职责：权威键 ↔ 别名映射；引用完整性的判断依据。
//! 关键类型：`MasterIndex{keys, alias_to_key}`、`MasterError::AliasConflict`。
//! 接口：`build(entries)`、`resolve(raw) -> Option<&str>`、`contains_key`。
//! 构建时机：清洗阶段构建，与发布状态无关——引用完整性针对主数据，不是针对已发布版本。
//! 边界：主键缺失的记录不登记；别名冲突直接拒绝（`AliasConflict`）。
//!
//! 另含 INV-12 的机构隔离：`org_scope` 单值 + 发布前校验（`check_org_scope`）。

use std::collections::{BTreeMap, BTreeSet};

use crate::record::Record;

// ---------------------------------------------------------------------------
// 错误
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MasterError {
    #[error("别名冲突：master={master} alias={alias} 已指向 {existing}，本次指向 {incoming}")]
    AliasConflict {
        master: String,
        alias: String,
        existing: String,
        incoming: String,
    },
    #[error("主数据键为空：master={0}")]
    EmptyKey(String),
    #[error("机构范围冲突：期望 {expected}，记录中出现 {found}")]
    OrgScopeConflict { expected: String, found: String },
    #[error("机构范围为空")]
    EmptyOrgScope,
}

// ---------------------------------------------------------------------------
// 条目与索引
// ---------------------------------------------------------------------------

/// 一条主数据登记：权威键 + 别名列表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MasterEntry {
    /// 主数据表名：`products` | `customers`。
    pub master: String,
    /// 权威键（如 `P0001`）。
    pub key: String,
    /// 别名（如 `SKU-001`、旧系统编码）。
    pub aliases: Vec<String>,
}

impl MasterEntry {
    pub fn new(
        master: impl Into<String>,
        key: impl Into<String>,
        aliases: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            master: master.into(),
            key: key.into(),
            aliases: aliases.into_iter().map(Into::into).collect(),
        }
    }
}

/// 主数据索引：权威键集合 + 别名 → 权威键映射。
///
/// 两个集合都用 `BTree*`，保证遍历顺序确定（不依赖哈希顺序）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MasterIndex {
    /// (master, key) 集合。
    keys: BTreeSet<(String, String)>,
    /// (master, alias) → key。
    alias_to_key: BTreeMap<(String, String), String>,
}

impl MasterIndex {
    /// 从条目构建索引。
    ///
    /// - 主键为空的条目直接拒绝（`EmptyKey`）。
    /// - 同一 `(master, alias)` 指向不同 key 时拒绝（`AliasConflict`）。
    /// - 同一 `(master, alias)` 重复指向同一 key 是幂等的，允许。
    pub fn build(entries: impl IntoIterator<Item = MasterEntry>) -> Result<Self, MasterError> {
        let mut idx = MasterIndex::default();
        for e in entries {
            if e.key.trim().is_empty() {
                return Err(MasterError::EmptyKey(e.master));
            }
            idx.keys.insert((e.master.clone(), e.key.clone()));
            for alias in e.aliases {
                let slot = (e.master.clone(), alias.clone());
                match idx.alias_to_key.get(&slot) {
                    Some(existing) if existing != &e.key => {
                        return Err(MasterError::AliasConflict {
                            master: e.master,
                            alias,
                            existing: existing.clone(),
                            incoming: e.key,
                        });
                    }
                    _ => {
                        idx.alias_to_key.insert(slot, e.key.clone());
                    }
                }
            }
        }
        Ok(idx)
    }

    /// 解析原始值：先按权威键命中，再按别名命中；都不命中返回 `None`。
    pub fn resolve(&self, raw: &str) -> Option<&str> {
        // 权威键优先：别名与键同名时以键为准
        for (master, key) in &self.keys {
            let _ = master;
            if key == raw {
                return Some(key.as_str());
            }
        }
        self.alias_to_key
            .iter()
            .find(|((_, alias), _)| alias == raw)
            .map(|(_, key)| key.as_str())
    }

    /// 在指定主数据表内解析（避免跨表同名别名串表）。
    pub fn resolve_in(&self, master: &str, raw: &str) -> Option<&str> {
        if self.keys.contains(&(master.to_string(), raw.to_string())) {
            return self
                .keys
                .get(&(master.to_string(), raw.to_string()))
                .map(|(_, k)| k.as_str());
        }
        self.alias_to_key
            .get(&(master.to_string(), raw.to_string()))
            .map(|k| k.as_str())
    }

    /// 权威键是否存在。
    pub fn contains_key(&self, key: &str) -> bool {
        self.keys.iter().any(|(_, k)| k == key)
    }

    /// 在指定主数据表内判断权威键是否存在。
    pub fn contains_key_in(&self, master: &str, key: &str) -> bool {
        self.keys.contains(&(master.to_string(), key.to_string()))
    }

    /// 权威键数量。
    pub fn key_count(&self) -> usize {
        self.keys.len()
    }

    /// 别名数量。
    pub fn alias_count(&self) -> usize {
        self.alias_to_key.len()
    }

    /// 按 (master, key) 升序返回全部权威键。
    pub fn keys(&self) -> impl Iterator<Item = (&str, &str)> {
        self.keys.iter().map(|(m, k)| (m.as_str(), k.as_str()))
    }

    /// 按 (master, alias) 升序返回全部别名映射。
    pub fn aliases(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        self.alias_to_key
            .iter()
            .map(|((m, a), k)| (m.as_str(), a.as_str(), k.as_str()))
    }
}

// ---------------------------------------------------------------------------
// 机构隔离（INV-12）
// ---------------------------------------------------------------------------

/// 机构范围：单值。一个数据集版本只能属于一个机构。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OrgScope(String);

impl OrgScope {
    pub fn new(s: impl Into<String>) -> Result<Self, MasterError> {
        let s = s.into();
        if s.trim().is_empty() {
            return Err(MasterError::EmptyOrgScope);
        }
        Ok(OrgScope(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// 记录中承载机构范围的字段名。
pub const ORG_SCOPE_FIELD: &str = "org_scope";

/// 发布前校验：批次内所有记录的 `org_scope` 必须与期望值一致，且不得出现第二个机构。
///
/// - 记录未带 `org_scope` 字段时视为「未声明」，不参与冲突判定（由调用方决定是否要求必填）。
/// - 出现与 `expected` 不同的值 → `OrgScopeConflict`（INV-12：不同机构数据不混合发布）。
pub fn check_org_scope(records: &[Record], expected: &OrgScope) -> Result<(), MasterError> {
    for rec in records {
        if let Some(v) = rec.text(ORG_SCOPE_FIELD) {
            if v != expected.as_str() {
                return Err(MasterError::OrgScopeConflict {
                    expected: expected.as_str().to_string(),
                    found: v.to_string(),
                });
            }
        }
    }
    Ok(())
}

/// 从记录集合推断唯一机构范围；出现多个不同值即拒绝。
pub fn infer_org_scope(records: &[Record]) -> Result<Option<OrgScope>, MasterError> {
    let mut found: Option<String> = None;
    for rec in records {
        if let Some(v) = rec.text(ORG_SCOPE_FIELD) {
            match &found {
                None => found = Some(v.to_string()),
                Some(existing) if existing != v => {
                    return Err(MasterError::OrgScopeConflict {
                        expected: existing.clone(),
                        found: v.to_string(),
                    });
                }
                _ => {}
            }
        }
    }
    match found {
        None => Ok(None),
        Some(s) => Ok(Some(OrgScope::new(s)?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Value;

    fn entry(master: &str, key: &str, aliases: &[&str]) -> MasterEntry {
        MasterEntry::new(master, key, aliases.iter().copied())
    }

    #[test]
    fn build_and_resolve_by_key_and_alias() {
        let idx = MasterIndex::build([
            entry("products", "P0001", &["SKU-001", "OLD-1"]),
            entry("products", "P0002", &["SKU-002"]),
        ])
        .unwrap();
        assert_eq!(idx.key_count(), 2);
        assert_eq!(idx.alias_count(), 3);
        assert_eq!(idx.resolve("P0001"), Some("P0001"));
        assert_eq!(idx.resolve("SKU-001"), Some("P0001"));
        assert_eq!(idx.resolve("OLD-1"), Some("P0001"));
        assert_eq!(idx.resolve("SKU-002"), Some("P0002"));
        assert_eq!(idx.resolve("NOPE"), None);
        assert!(idx.contains_key("P0001"));
        assert!(!idx.contains_key("SKU-001"));
    }

    #[test]
    fn alias_conflict_is_rejected() {
        let err = MasterIndex::build([
            entry("products", "P0001", &["SKU-001"]),
            entry("products", "P0002", &["SKU-001"]),
        ])
        .unwrap_err();
        assert_eq!(
            err,
            MasterError::AliasConflict {
                master: "products".into(),
                alias: "SKU-001".into(),
                existing: "P0001".into(),
                incoming: "P0002".into(),
            }
        );
    }

    #[test]
    fn same_alias_same_key_is_idempotent() {
        let idx = MasterIndex::build([
            entry("products", "P0001", &["SKU-001"]),
            entry("products", "P0001", &["SKU-001"]),
        ])
        .unwrap();
        assert_eq!(idx.key_count(), 1);
        assert_eq!(idx.alias_count(), 1);
    }

    #[test]
    fn empty_key_is_rejected() {
        let err = MasterIndex::build([entry("products", "  ", &["SKU-001"])]).unwrap_err();
        assert_eq!(err, MasterError::EmptyKey("products".into()));
    }

    #[test]
    fn resolve_in_does_not_cross_master_tables() {
        let idx = MasterIndex::build([
            entry("products", "P0001", &["A-1"]),
            entry("customers", "C0001", &["A-1"]),
        ])
        .unwrap();
        assert_eq!(idx.resolve_in("products", "A-1"), Some("P0001"));
        assert_eq!(idx.resolve_in("customers", "A-1"), Some("C0001"));
        assert_eq!(idx.resolve_in("products", "C0001"), None);
    }

    #[test]
    fn iteration_order_is_deterministic() {
        let idx = MasterIndex::build([
            entry("products", "P0002", &["b"]),
            entry("products", "P0001", &["a"]),
        ])
        .unwrap();
        let keys: Vec<(&str, &str)> = idx.keys().collect();
        assert_eq!(keys, vec![("products", "P0001"), ("products", "P0002")]);
        let aliases: Vec<(&str, &str, &str)> = idx.aliases().collect();
        assert_eq!(
            aliases,
            vec![("products", "a", "P0001"), ("products", "b", "P0002")]
        );
    }

    // ---- INV-12 机构隔离 ----

    fn rec_with_scope(scope: &str) -> Record {
        let mut r = Record::new();
        r.set(ORG_SCOPE_FIELD, Value::text(scope));
        r
    }

    #[test]
    fn org_scope_single_value_passes() {
        let expected = OrgScope::new("ORG_HQ").unwrap();
        let recs = vec![rec_with_scope("ORG_HQ"), rec_with_scope("ORG_HQ")];
        assert!(check_org_scope(&recs, &expected).is_ok());
    }

    #[test]
    fn mixed_org_scope_is_rejected() {
        let expected = OrgScope::new("ORG_HQ").unwrap();
        let recs = vec![rec_with_scope("ORG_HQ"), rec_with_scope("ORG_BRANCH")];
        let err = check_org_scope(&recs, &expected).unwrap_err();
        assert_eq!(
            err,
            MasterError::OrgScopeConflict {
                expected: "ORG_HQ".into(),
                found: "ORG_BRANCH".into(),
            }
        );
    }

    #[test]
    fn infer_org_scope_rejects_multiple_values() {
        let recs = vec![rec_with_scope("ORG_HQ"), rec_with_scope("ORG_BRANCH")];
        assert!(matches!(
            infer_org_scope(&recs),
            Err(MasterError::OrgScopeConflict { .. })
        ));
        let ok = vec![rec_with_scope("ORG_HQ")];
        assert_eq!(infer_org_scope(&ok).unwrap().unwrap().as_str(), "ORG_HQ");
        assert!(infer_org_scope(&[]).unwrap().is_none());
    }

    #[test]
    fn empty_org_scope_is_rejected() {
        assert_eq!(OrgScope::new("  ").unwrap_err(), MasterError::EmptyOrgScope);
    }
}

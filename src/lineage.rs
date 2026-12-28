//! lineage · 血缘图、影响分析与版本 diff（T-41 / T-42）
//!
//! 职责：源 / 规则 / 数据集之间的依赖图；影响分析；批次重发对比。
//! 方向（INV-10）：边固定为「被依赖 → 依赖方」；`add_reference(referenced, referencer)`
//! 参数顺序同此。影响分析沿正向边做 BFS 可达闭包，得到「谁依赖我」。
//! 算法：BFS 可达闭包，`BTreeSet` 去重并保证升序；每节点最多入队一次，有环也终止。
//! 确定性：所有容器为 `BTreeSet` / `BTreeMap`，输出按节点名升序。

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::record::Record;

// ---------------------------------------------------------------------------
// 节点
// ---------------------------------------------------------------------------

/// 血缘节点：源 / 规则 / 数据集。落库文本形如 `source:SRC_PRODUCT`。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Node {
    Source(String),
    Rule(String),
    Dataset(String),
}

impl Node {
    pub fn source(id: impl Into<String>) -> Self {
        Node::Source(id.into())
    }

    pub fn rule(id: impl Into<String>) -> Self {
        Node::Rule(id.into())
    }

    pub fn dataset(id: impl Into<String>) -> Self {
        Node::Dataset(id.into())
    }

    /// 落库文本：`source:SRC_PRODUCT` / `rule:normalize_date` / `dataset:products`。
    pub fn id(&self) -> String {
        match self {
            Node::Source(s) => format!("source:{s}"),
            Node::Rule(s) => format!("rule:{s}"),
            Node::Dataset(s) => format!("dataset:{s}"),
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        let (kind, name) = id.split_once(':')?;
        if name.is_empty() {
            return None;
        }
        match kind {
            "source" => Some(Node::Source(name.to_string())),
            "rule" => Some(Node::Rule(name.to_string())),
            "dataset" => Some(Node::Dataset(name.to_string())),
            _ => None,
        }
    }
}

/// 影响分析输出用的显示名：数据集节点显示裸名（`products`），其余显示完整 id。
fn display_name(id: &str) -> String {
    id.strip_prefix("dataset:").unwrap_or(id).to_string()
}

// ---------------------------------------------------------------------------
// 图
// ---------------------------------------------------------------------------

/// 血缘图。`edges` 为派生边（derive），`refs` 为引用边（reference），
/// 两者方向都是「被依赖 → 依赖方」。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineageGraph {
    edges: BTreeSet<(String, String)>,
    refs: BTreeSet<(String, String)>,
    /// 派生边邻接表：被依赖 → 依赖方集合。
    dependents: BTreeMap<String, BTreeSet<String>>,
    /// 引用边邻接表。
    ref_dependents: BTreeMap<String, BTreeSet<String>>,
}

impl LineageGraph {
    pub fn new() -> Self {
        Self::default()
    }

    /// 加一条派生边：`from` 被 `to` 依赖（`from` → `to`）。
    pub fn add_edge(&mut self, from: impl Into<String>, to: impl Into<String>) {
        let (from, to) = (from.into(), to.into());
        if from == to {
            return;
        }
        self.edges.insert((from.clone(), to.clone()));
        self.dependents.entry(from).or_default().insert(to);
    }

    /// 加一条引用边：`referenced` 被 `referencer` 引用（`referenced` → `referencer`）。
    /// 参数顺序与边方向一致（INV-10）。
    pub fn add_reference(&mut self, referenced: impl Into<String>, referencer: impl Into<String>) {
        let (referenced, referencer) = (referenced.into(), referencer.into());
        if referenced == referencer {
            return;
        }
        self.refs.insert((referenced.clone(), referencer.clone()));
        self.ref_dependents
            .entry(referenced)
            .or_default()
            .insert(referencer);
    }

    /// 全部派生边，按 (from, to) 升序。
    pub fn edges(&self) -> impl Iterator<Item = (&str, &str)> {
        self.edges.iter().map(|(a, b)| (a.as_str(), b.as_str()))
    }

    /// 全部引用边，按 (from, to) 升序。
    pub fn references(&self) -> impl Iterator<Item = (&str, &str)> {
        self.refs.iter().map(|(a, b)| (a.as_str(), b.as_str()))
    }

    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    pub fn reference_count(&self) -> usize {
        self.refs.len()
    }

    /// 影响分析：从 `change` 出发沿「被依赖 → 依赖方」做 BFS 可达闭包。
    ///
    /// - `include_refs = false` 只走派生边；`true` 同时走引用边。
    /// - 结果按节点名升序（`BTreeSet`），不含起点自身。
    /// - 每节点最多入队一次，有环也终止。
    pub fn impact(&self, change: &str, include_refs: bool) -> Vec<String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        queue.push_back(change.to_string());

        while let Some(cur) = queue.pop_front() {
            let mut next: Vec<&String> = Vec::new();
            if let Some(set) = self.dependents.get(&cur) {
                next.extend(set.iter());
            }
            if include_refs {
                if let Some(set) = self.ref_dependents.get(&cur) {
                    next.extend(set.iter());
                }
            }
            for n in next {
                if n == change {
                    continue;
                }
                if seen.insert(n.clone()) {
                    queue.push_back(n.clone());
                }
            }
        }

        seen.into_iter().map(|id| display_name(&id)).collect()
    }

    /// 影响分析（节点形式，保留完整 id）。
    pub fn impact_nodes(&self, change: &str, include_refs: bool) -> Vec<String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        queue.push_back(change.to_string());
        while let Some(cur) = queue.pop_front() {
            let mut next: Vec<&String> = Vec::new();
            if let Some(set) = self.dependents.get(&cur) {
                next.extend(set.iter());
            }
            if include_refs {
                if let Some(set) = self.ref_dependents.get(&cur) {
                    next.extend(set.iter());
                }
            }
            for n in next {
                if n == change {
                    continue;
                }
                if seen.insert(n.clone()) {
                    queue.push_back(n.clone());
                }
            }
        }
        seen.into_iter().collect()
    }
}

// ---------------------------------------------------------------------------
// 固定边表（T-42：血缘边初始化）
// ---------------------------------------------------------------------------

/// 固定血缘边表：`(from, to, kind)`，`kind` 为 `derive` 或 `reference`。
/// 与固定验收集基线对齐：
/// - `rule:normalize_date` 影响 `customers,products,transactions`
/// - `source:SRC_PRODUCT` 影响 `products`；含引用边时再影响 `transactions`
pub const SEED_EDGES: &[(&str, &str, &str)] = &[
    ("source:SRC_PRODUCT", "dataset:products", "derive"),
    ("source:SRC_CUSTOMER", "dataset:customers", "derive"),
    ("source:SRC_TRANSACTION", "dataset:transactions", "derive"),
    ("rule:normalize_date", "dataset:products", "derive"),
    ("rule:normalize_date", "dataset:customers", "derive"),
    ("rule:normalize_date", "dataset:transactions", "derive"),
    ("rule:money_to_cents", "dataset:products", "derive"),
    ("rule:money_to_cents", "dataset:transactions", "derive"),
    ("rule:digits_only", "dataset:customers", "derive"),
    ("rule:map_enum", "dataset:customers", "derive"),
    ("dataset:products", "dataset:transactions", "reference"),
];

/// 由固定边表构建血缘图。
pub fn seed_graph() -> LineageGraph {
    let mut g = LineageGraph::new();
    for (from, to, kind) in SEED_EDGES {
        match *kind {
            "reference" => g.add_reference(*from, *to),
            _ => g.add_edge(*from, *to),
        }
    }
    g
}

// ---------------------------------------------------------------------------
// 版本 diff（T-42）
// ---------------------------------------------------------------------------

/// 变更类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChangeKind {
    Added,
    Removed,
    Modified,
}

impl ChangeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ChangeKind::Added => "added",
            ChangeKind::Removed => "removed",
            ChangeKind::Modified => "modified",
        }
    }
}

/// 一条记录级变更。`fields` 为发生变化的字段名（升序）；新增/删除时为空。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub record_key: String,
    pub kind: ChangeKind,
    pub fields: Vec<String>,
}

/// 双指针归并 diff：`before` / `after` 均按 `record_key` 升序。
///
/// 输出按 `record_key` 升序；同一 key 字段集合不同则记 `Modified`，
/// 字段名按 `BTreeMap` 升序给出。
pub fn diff(before: &[(String, Record)], after: &[(String, Record)]) -> Vec<Change> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < before.len() && j < after.len() {
        let (bk, bv) = &before[i];
        let (ak, av) = &after[j];
        match bk.cmp(ak) {
            std::cmp::Ordering::Less => {
                out.push(Change {
                    record_key: bk.clone(),
                    kind: ChangeKind::Removed,
                    fields: Vec::new(),
                });
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(Change {
                    record_key: ak.clone(),
                    kind: ChangeKind::Added,
                    fields: Vec::new(),
                });
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                if bv != av {
                    let mut fields: BTreeSet<String> = BTreeSet::new();
                    for (f, v) in bv.iter() {
                        if av.get(f) != v {
                            fields.insert(f.clone());
                        }
                    }
                    for (f, _) in av.iter() {
                        if !bv.contains(f) {
                            fields.insert(f.clone());
                        }
                    }
                    out.push(Change {
                        record_key: bk.clone(),
                        kind: ChangeKind::Modified,
                        fields: fields.into_iter().collect(),
                    });
                }
                i += 1;
                j += 1;
            }
        }
    }
    while i < before.len() {
        out.push(Change {
            record_key: before[i].0.clone(),
            kind: ChangeKind::Removed,
            fields: Vec::new(),
        });
        i += 1;
    }
    while j < after.len() {
        out.push(Change {
            record_key: after[j].0.clone(),
            kind: ChangeKind::Added,
            fields: Vec::new(),
        });
        j += 1;
    }
    out
}

/// 把 `(record_key, Record)` 列表按 key 升序排序（diff 的前置条件）。
pub fn sort_records(mut rows: Vec<(String, Record)>) -> Vec<(String, Record)> {
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Value;

    fn rec(pairs: &[(&str, &str)]) -> Record {
        let mut r = Record::new();
        for (k, v) in pairs {
            r.set(*k, Value::text(*v));
        }
        r
    }

    #[test]
    fn edge_direction_is_dependency_to_dependent() {
        let mut g = LineageGraph::new();
        g.add_edge("source:SRC_PRODUCT", "dataset:products");
        // 正向：源被数据集依赖 → 影响分析从源出发能到 products
        assert_eq!(g.impact("source:SRC_PRODUCT", false), vec!["products"]);
        // 反向：从 products 出发不应回到源（INV-10）
        assert!(g.impact("dataset:products", false).is_empty());
    }

    #[test]
    fn impact_is_transitive_and_sorted() {
        let g = seed_graph();
        assert_eq!(
            g.impact("rule:normalize_date", false),
            vec!["customers", "products", "transactions"]
        );
        assert_eq!(g.impact("source:SRC_PRODUCT", false), vec!["products"]);
    }

    #[test]
    fn reference_edges_only_counted_when_requested() {
        let g = seed_graph();
        assert_eq!(g.impact("source:SRC_PRODUCT", false), vec!["products"]);
        assert_eq!(
            g.impact("source:SRC_PRODUCT", true),
            vec!["products", "transactions"]
        );
    }

    #[test]
    fn cycle_terminates_and_dedups() {
        let mut g = LineageGraph::new();
        g.add_edge("dataset:a", "dataset:b");
        g.add_edge("dataset:b", "dataset:c");
        g.add_edge("dataset:c", "dataset:a"); // 环
        let got = g.impact("dataset:a", false);
        assert_eq!(got, vec!["b", "c"]);
    }

    #[test]
    fn self_edge_is_ignored() {
        let mut g = LineageGraph::new();
        g.add_edge("dataset:a", "dataset:a");
        assert_eq!(g.edge_count(), 0);
        assert!(g.impact("dataset:a", false).is_empty());
    }

    #[test]
    fn add_reference_argument_order_matches_direction() {
        let mut g = LineageGraph::new();
        g.add_reference("dataset:products", "dataset:transactions");
        assert_eq!(g.impact("dataset:products", true), vec!["transactions"]);
        assert!(g.impact("dataset:transactions", true).is_empty());
    }

    #[test]
    fn node_roundtrip() {
        for n in [
            Node::source("SRC_PRODUCT"),
            Node::rule("normalize_date"),
            Node::dataset("products"),
        ] {
            assert_eq!(Node::parse(&n.id()), Some(n));
        }
        assert_eq!(Node::parse("bogus"), None);
    }

    #[test]
    fn diff_reports_added_removed_modified_in_key_order() {
        let before = vec![
            ("P0001".to_string(), rec(&[("id", "P0001"), ("risk", "R2")])),
            ("P0002".to_string(), rec(&[("id", "P0002"), ("risk", "R1")])),
            ("P0003".to_string(), rec(&[("id", "P0003")])),
        ];
        let after = vec![
            ("P0001".to_string(), rec(&[("id", "P0001"), ("risk", "R3")])),
            ("P0002".to_string(), rec(&[("id", "P0002"), ("risk", "R1")])),
            ("P0004".to_string(), rec(&[("id", "P0004")])),
        ];
        let got = diff(&before, &after);
        assert_eq!(
            got,
            vec![
                Change {
                    record_key: "P0001".into(),
                    kind: ChangeKind::Modified,
                    fields: vec!["risk".into()],
                },
                Change {
                    record_key: "P0003".into(),
                    kind: ChangeKind::Removed,
                    fields: vec![],
                },
                Change {
                    record_key: "P0004".into(),
                    kind: ChangeKind::Added,
                    fields: vec![],
                },
            ]
        );
    }

    #[test]
    fn diff_of_identical_sets_is_empty() {
        let rows = vec![("P0001".to_string(), rec(&[("id", "P0001")]))];
        assert!(diff(&rows, &rows).is_empty());
    }

    #[test]
    fn diff_detects_added_field() {
        let before = vec![("P0001".to_string(), rec(&[("id", "P0001")]))];
        let after = vec![("P0001".to_string(), rec(&[("id", "P0001"), ("risk", "R3")]))];
        let got = diff(&before, &after);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].kind, ChangeKind::Modified);
        assert_eq!(got[0].fields, vec!["risk".to_string()]);
    }
}

#!/usr/bin/env bash
# P1 泄露扫描（INV-07）· 设计文档 v1.1 第 10.1 节「对抗测试：掩码不泄露、泄露扫描器」
#
# 用法：
#   scripts/leak_scan.sh <db_path> [log_file ...]
#
# 做什么：
#   1. 从 clean_record 中提取敏感原值（mobile / id_card / bank_card / name）
#   2. 在 audit_record、event_outbox、以及给定日志文件中逐条统计原值出现次数
#   3. 输出 leaks=<n>；leaks 必须为 0，否则退出码 1
#
# 只报位置（表名 + 主键），不回显原值本身。

set -euo pipefail

DB="${1:-}"
if [ -z "$DB" ] || [ ! -f "$DB" ]; then
  echo "用法: scripts/leak_scan.sh <db_path> [log_file ...]" >&2
  exit 2
fi
shift || true

python3 - "$DB" "$@" <<'PY'
import sqlite3, sys, json

db = sys.argv[1]
logs = sys.argv[2:]

con = sqlite3.connect(db)
con.row_factory = sqlite3.Row

# 1) 敏感原值集合：来自 clean_record 的 payload
needles = set()
for row in con.execute("SELECT payload FROM clean_record"):
    try:
        rec = json.loads(row["payload"])
    except Exception:
        continue
    fields = rec.get("fields", rec) if isinstance(rec, dict) else {}
    for f in ("mobile", "id_card", "bank_card", "name"):
        cell = fields.get(f)
        if isinstance(cell, dict):
            cell = cell.get("v")
        if isinstance(cell, str) and cell:
            needles.add(cell)

needles = sorted(needles)
hits = []

# 2) 审计
for r in con.execute(
    "SELECT audit_id, correlation_id, actor, action, target, at FROM audit_record ORDER BY audit_id"
):
    blob = "|".join(str(r[k]) for k in ("correlation_id", "actor", "action", "target", "at"))
    if any(n in blob for n in needles):
        hits.append(f"audit_record#{r['audit_id']}")

# 3) 事件
for r in con.execute(
    "SELECT event_id, occurred_at, correlation_id, payload FROM event_outbox ORDER BY event_id"
):
    blob = "|".join(str(r[k]) for k in ("event_id", "occurred_at", "correlation_id", "payload"))
    if any(n in blob for n in needles):
        hits.append(f"event_outbox#{r['event_id']}")

# 4) 日志
for path in logs:
    try:
        with open(path, encoding="utf-8", errors="replace") as fh:
            for i, line in enumerate(fh):
                if any(n in line for n in needles):
                    hits.append(f"log:{path}#{i}")
    except FileNotFoundError:
        pass

print(f"p1 audit leaks={len(hits)} sensitive_values={len(needles)}")
for h in hits:
    print(f"  hit {h}")
sys.exit(0 if not hits else 1)
PY

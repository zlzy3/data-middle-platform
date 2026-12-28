#!/usr/bin/env bash
# restore.sh · P1 恢复（含恢复演练模式）
# 用法：
#   演练（不动生产库）：DB=/var/lib/p1/p1.db BACKUP=/var/backups/p1/p1-xxx.db.gz DRILL=1 bash deploy/restore.sh
#   正式恢复：          DB=/var/lib/p1/p1.db BACKUP=/var/backups/p1/p1-xxx.db.gz bash deploy/restore.sh
# 高风险：正式恢复会停服并替换数据库文件。执行前请确认已有一份当前库的备份。
set -euo pipefail

DB="${DB:-/var/lib/p1/p1.db}"
BACKUP="${BACKUP:?必须指定 BACKUP=/path/to/p1-xxx.db.gz}"
DRILL="${DRILL:-0}"
SERVICE="${SERVICE:-p1.service}"

log() { printf '[restore] %s\n' "$*"; }
die() { printf '[restore][ERROR] %s\n' "$*" >&2; exit 1; }

[[ -f "$BACKUP" ]] || die "备份文件不存在：$BACKUP"
command -v sqlite3 >/dev/null || die "缺少 sqlite3"

# ---- 1. 校验 sha256 ----
if [[ -f "$BACKUP.sha256" ]]; then
  log "校验 sha256"
  ( cd "$(dirname "$BACKUP")" && sha256sum -c "$(basename "$BACKUP").sha256" ) || die "sha256 不匹配，拒绝恢复"
else
  log "警告：未找到 $BACKUP.sha256，跳过校验和验证"
fi

# ---- 2. 解压到临时文件并做完整性检查 ----
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
gzip -dc "$BACKUP" > "$WORK/restore.db"
RESULT="$(sqlite3 "$WORK/restore.db" 'PRAGMA integrity_check;')"
[[ "$RESULT" == "ok" ]] || die "备份文件 integrity_check 失败：$RESULT"
log "备份文件 integrity_check=ok"

# ---- 3. 演练模式：只验证，不碰生产 ----
if [[ "$DRILL" == "1" ]]; then
  log "演练模式：备份可恢复，未改动 $DB"
  sqlite3 "$WORK/restore.db" "SELECT 'tables='||count(*) FROM sqlite_master WHERE type='table';"
  sqlite3 "$WORK/restore.db" "SELECT 'audit_rows='||count(*) FROM audit_record;"
  exit 0
fi

# ---- 4. 正式恢复：先给当前库留一份回滚副本 ----
if [[ -f "$DB" ]]; then
  ROLLBACK="$DB.pre-restore-$(date +%Y%m%d-%H%M%S)"
  log "保存当前库为回滚副本：$ROLLBACK"
  sqlite3 "$DB" ".timeout 10000" ".backup '$ROLLBACK'"
  chmod 0640 "$ROLLBACK"
fi

# ---- 5. 停服 → 替换 → 启服 ----
log "停止 $SERVICE"
systemctl stop "$SERVICE"
install -m 0640 "$WORK/restore.db" "$DB"
chown p1:p1 "$DB" 2>/dev/null || true
# 清理 WAL/SHM，避免旧日志回放覆盖恢复结果
rm -f "$DB-wal" "$DB-shm"
log "启动 $SERVICE"
systemctl start "$SERVICE"
sleep 2
systemctl is-active --quiet "$SERVICE" || die "服务启动失败，请用回滚副本恢复：$ROLLBACK"
log "恢复完成。回滚命令：systemctl stop $SERVICE && cp $ROLLBACK $DB && systemctl start $SERVICE"

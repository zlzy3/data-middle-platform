#!/usr/bin/env bash
# backup.sh · P1 SQLite 在线备份（不锁库、不中断服务）
# 用法：DB=/var/lib/p1/p1.db BACKUP_DIR=/var/backups/p1 bash deploy/backup.sh
# 产出：$BACKUP_DIR/p1-YYYYmmdd-HHMMSS.db.gz + .sha256
# 保留：KEEP_DAYS 天（默认 14），按文件名时间戳清理
set -euo pipefail

DB="${DB:-/var/lib/p1/p1.db}"
BACKUP_DIR="${BACKUP_DIR:-/var/backups/p1}"
KEEP_DAYS="${KEEP_DAYS:-14}"
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="$BACKUP_DIR/p1-$STAMP.db"
TMP="$OUT.tmp"

log() { printf '[backup] %s\n' "$*"; }
die() { printf '[backup][ERROR] %s\n' "$*" >&2; exit 1; }

[[ -f "$DB" ]] || die "数据库不存在：$DB"
command -v sqlite3 >/dev/null || die "缺少 sqlite3"
mkdir -p "$BACKUP_DIR"

# ---- 1. 在线备份：.backup 走 SQLite 备份 API，WAL 下也一致 ----
log "备份 $DB → $OUT"
sqlite3 "$DB" ".timeout 10000" ".backup '$TMP'"

# ---- 2. 完整性校验（备份文件本身）----
RESULT="$(sqlite3 "$TMP" 'PRAGMA integrity_check;')"
if [[ "$RESULT" != "ok" ]]; then
  rm -f "$TMP"
  die "integrity_check 失败：$RESULT"
fi
log "integrity_check=ok"

# ---- 3. 压缩 + 校验和 ----
gzip -9 -c "$TMP" > "$OUT.gz"
rm -f "$TMP"
( cd "$BACKUP_DIR" && sha256sum "$(basename "$OUT.gz")" > "$(basename "$OUT.gz").sha256" )
chmod 0640 "$OUT.gz" "$OUT.gz.sha256"
log "产出 $(basename "$OUT.gz") ($(du -h "$OUT.gz" | cut -f1))"

# ---- 4. 清理过期备份 ----
find "$BACKUP_DIR" -maxdepth 1 -name 'p1-*.db.gz' -mtime "+$KEEP_DAYS" -print -delete || true
find "$BACKUP_DIR" -maxdepth 1 -name 'p1-*.db.gz.sha256' -mtime "+$KEEP_DAYS" -print -delete || true

# ---- 5. 写一份最新备份时间戳，供 healthcheck 判断新鲜度 ----
date +%s > "$BACKUP_DIR/.last_backup_epoch"
log "完成"

#!/usr/bin/env bash
# healthcheck.sh · P1 存活探针 + Prometheus textfile 指标
# 用法：bash deploy/healthcheck.sh
# 输出：$TEXTFILE_DIR/p1.prom（默认 /var/lib/node_exporter/textfile_collector/p1.prom）
# 退出码：0 健康，1 异常（便于 systemd timer / cron 告警）
set -uo pipefail

BASE_URL="${BASE_URL:-http://127.0.0.1:8080}"
DB="${DB:-/var/lib/p1/p1.db}"
BACKUP_DIR="${BACKUP_DIR:-/var/backups/p1}"
TEXTFILE_DIR="${TEXTFILE_DIR:-/var/lib/node_exporter/textfile_collector}"
MAX_BACKUP_AGE_H="${MAX_BACKUP_AGE_H:-26}"
DISK_WARN_PCT="${DISK_WARN_PCT:-85}"

TMP="$(mktemp)"
trap 'rm -f "$TMP"' EXIT

# ---- 1. 探针：/admin 应 200；未登录 /api/me 应 401 ----
ADMIN_CODE="$(curl -s -o /dev/null -m 5 -w '%{http_code}' "$BASE_URL/admin" 2>/dev/null || true)"
ME_CODE="$(curl -s -o /dev/null -m 5 -w '%{http_code}' "$BASE_URL/api/me" 2>/dev/null || true)"
ADMIN_CODE="${ADMIN_CODE:-000}"
ME_CODE="${ME_CODE:-000}"

ADMIN_OK=0; [[ "$ADMIN_CODE" == "200" ]] && ADMIN_OK=1
ME_OK=0;    [[ "$ME_CODE" == "401" ]] && ME_OK=1
UP=0;       [[ "$ADMIN_OK" == "1" && "$ME_OK" == "1" ]] && UP=1

# ---- 2. 数据库文件 ----
DB_OK=0; DB_BYTES=0
if [[ -f "$DB" ]]; then
  DB_OK=1
  DB_BYTES="$(stat -c %s "$DB")"
fi

# ---- 3. 磁盘余量 ----
DISK_PCT="$(df -P "$(dirname "$DB")" | awk 'NR==2{gsub("%","",$5); print $5}')"
DISK_OK=0; [[ "${DISK_PCT:-100}" -lt "$DISK_WARN_PCT" ]] && DISK_OK=1

# ---- 4. 备份新鲜度 ----
BACKUP_AGE_H=-1; BACKUP_OK=0
if [[ -f "$BACKUP_DIR/.last_backup_epoch" ]]; then
  LAST="$(cat "$BACKUP_DIR/.last_backup_epoch")"
  NOW="$(date +%s)"
  BACKUP_AGE_H=$(( (NOW - LAST) / 3600 ))
  [[ "$BACKUP_AGE_H" -le "$MAX_BACKUP_AGE_H" ]] && BACKUP_OK=1
fi

# ---- 5. 输出 Prometheus textfile ----
{
  echo "# HELP p1_up 1=服务存活（/admin=200 且 /api/me=401）"
  echo "# TYPE p1_up gauge"
  echo "p1_up $UP"
  echo "# HELP p1_probe_ok 各探针结果 1=通过"
  echo "# TYPE p1_probe_ok gauge"
  echo "p1_probe_ok{probe=\"admin\"} $ADMIN_OK"
  echo "p1_probe_ok{probe=\"api_me_unauth\"} $ME_OK"
  echo "# HELP p1_db_present 数据库文件存在 1=是"
  echo "# TYPE p1_db_present gauge"
  echo "p1_db_present $DB_OK"
  echo "# HELP p1_db_size_bytes 数据库文件大小"
  echo "# TYPE p1_db_size_bytes gauge"
  echo "p1_db_size_bytes $DB_BYTES"
  echo "# HELP p1_disk_used_percent 数据盘使用率"
  echo "# TYPE p1_disk_used_percent gauge"
  echo "p1_disk_used_percent ${DISK_PCT:-100}"
  echo "# HELP p1_backup_age_hours 距上次成功备份的小时数（-1=无记录）"
  echo "# TYPE p1_backup_age_hours gauge"
  echo "p1_backup_age_hours $BACKUP_AGE_H"
  echo "# HELP p1_backup_fresh 备份是否新鲜 1=是"
  echo "# TYPE p1_backup_fresh gauge"
  echo "p1_backup_fresh $BACKUP_OK"
} > "$TMP"

if [[ -d "$TEXTFILE_DIR" && -w "$TEXTFILE_DIR" ]]; then
  mv "$TMP" "$TEXTFILE_DIR/p1.prom"
  chmod 0644 "$TEXTFILE_DIR/p1.prom"
else
  cat "$TMP"
fi

# ---- 6. 退出码 ----
if [[ "$UP" == "1" && "$DB_OK" == "1" && "$DISK_OK" == "1" && "$BACKUP_OK" == "1" ]]; then
  exit 0
fi
printf '[healthcheck] 异常 up=%s admin=%s me=%s db=%s disk=%s%% backup_age=%sh\n' \
  "$UP" "$ADMIN_CODE" "$ME_CODE" "$DB_OK" "$DISK_PCT" "$BACKUP_AGE_H" >&2
exit 1

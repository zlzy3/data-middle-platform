#!/usr/bin/env bash
# install.sh · P1 首次部署（Debian 12 / Ubuntu 22.04，root 执行）
# 用法：sudo bash deploy/install.sh [二进制路径]
# 幂等：重复执行只更新二进制与 unit，不动已有数据库。
set -euo pipefail

BIN_SRC="${1:-./target/release/p1}"
APP_USER="p1"
APP_GROUP="p1"
PREFIX="/opt/p1"
DATA_DIR="/var/lib/p1"
BACKUP_DIR="/var/backups/p1"
LOG_DIR="/var/log/p1"
UNIT_DIR="/etc/systemd/system"

log() { printf '[install] %s\n' "$*"; }
die() { printf '[install][ERROR] %s\n' "$*" >&2; exit 1; }

[[ $EUID -eq 0 ]] || die "需要 root 执行"
[[ -x "$BIN_SRC" ]] || die "找不到可执行文件：$BIN_SRC（先 cargo build --release）"

# ---- 1. 专用用户（无登录 shell、无家目录）----
if ! id -u "$APP_USER" >/dev/null 2>&1; then
  log "创建系统用户 $APP_USER"
  useradd --system --no-create-home --shell /usr/sbin/nologin --user-group "$APP_USER"
else
  log "用户 $APP_USER 已存在，跳过"
fi

# ---- 2. 目录与权限 ----
install -d -m 0750 -o root -g "$APP_GROUP" "$PREFIX" "$PREFIX/bin"
install -d -m 0750 -o "$APP_USER" -g "$APP_GROUP" "$DATA_DIR"
install -d -m 0750 -o "$APP_USER" -g "$APP_GROUP" "$BACKUP_DIR"
install -d -m 0750 -o "$APP_USER" -g "$APP_GROUP" "$LOG_DIR"

# ---- 3. 安装二进制（原子替换，避免覆盖正在执行的 inode）----
log "安装二进制到 $PREFIX/bin/p1"
install -m 0750 -o root -g "$APP_GROUP" "$BIN_SRC" "$PREFIX/bin/p1.new"
mv -f "$PREFIX/bin/p1.new" "$PREFIX/bin/p1"
"$PREFIX/bin/p1" 2>&1 | head -1 || true

# ---- 4. 数据库文件权限（若已存在）----
if [[ -f "$DATA_DIR/p1.db" ]]; then
  chown "$APP_USER:$APP_GROUP" "$DATA_DIR/p1.db"
  chmod 0640 "$DATA_DIR/p1.db"
  log "已收紧 $DATA_DIR/p1.db 权限为 0640"
fi

# ---- 5. 安装 systemd unit 与备份定时器 ----
install -m 0644 deploy/p1.service "$UNIT_DIR/p1.service"
install -m 0644 deploy/p1-backup.service "$UNIT_DIR/p1-backup.service"
install -m 0644 deploy/p1-backup.timer "$UNIT_DIR/p1-backup.timer"
install -m 0750 -o root -g "$APP_GROUP" deploy/backup.sh "$PREFIX/bin/p1-backup.sh"
install -m 0750 -o root -g "$APP_GROUP" deploy/restore.sh "$PREFIX/bin/p1-restore.sh"
install -m 0750 -o root -g "$APP_GROUP" deploy/healthcheck.sh "$PREFIX/bin/p1-healthcheck.sh"

systemctl daemon-reload
systemctl enable --now p1.service
systemctl enable --now p1-backup.timer

# ---- 6. 自检 ----
sleep 2
systemctl --no-pager --full status p1.service | head -12
log "部署完成。下一步：配置 Nginx（deploy/nginx-p1.conf）并替换种子口令（见 DEPLOY_OPS.md 第 5 章）"

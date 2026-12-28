# P1 金融数据治理与数据中台 · 部署与运维手册

> 依据：设计文档 v1.1（第 3 章总体架构、第 9 章非功能设计、第 10 章测试策略）
> 适用版本：`p1-data-governance` 0.1.0（阶段 1—8，单二进制 `p1`）
> 适用环境：Debian 12 / Ubuntu 22.04，systemd，Nginx 1.18+，SQLite 3.40+
> 文档日期：2026-12-28

---

## 0. 结论先行

| 项 | 结论 |
|---|---|
| 交付形态 | **单进程、单二进制、单 SQLite 文件**（设计文档 3.1/3.2），无外部依赖、无独立前端工程 |
| 部署方式 | systemd 托管 `p1 serve`，只监听 `127.0.0.1:8080`；Nginx 终止 TLS 并反代 |
| 数据目录 | `/var/lib/p1/p1.db`（权限 0640，属主 `p1:p1`） |
| 备份 | `sqlite3 .backup` 在线备份 + `integrity_check` + sha256 + gzip，每日 02:30，保留 14 天 |
| 监控 | 无内置 `/health`、`/metrics` 端点（已确认 `src/web/routes.rs` 无 health 路由）；用 `/admin`=200 且 `/api/me`=401 作存活探针，由 `healthcheck.sh` 输出 Prometheus textfile 指标 |
| 安全 | 专用用户 + systemd 沙箱 + 防火墙只开 443 + 登录限流 + 种子口令必须替换 |
| 已知限制 | 见第 6 章（种子口令、Cookie 无 `Secure`、无内置指标端点、单实例） |

**风险提示（先读）**：`p1 serve` 启动时会自动执行 `001_init.sql` / `002_web.sql` 迁移并写入 6 个种子账号（`src/web/auth.rs` 的 `SEED_USERS`，注释明确写着"演示口令，生产化必须替换"）。**首次对外提供服务前必须完成第 5.1 节的口令替换**，否则等于把 `admin/admin123` 暴露在公网。

---

## 1. 架构与假设

### 1.1 运行拓扑

```
 客户端 ──HTTPS 443──▶ Nginx（TLS 终止 / 限流 / 安全头）
                          │  proxy_pass http://127.0.0.1:8080
                          ▼
                    p1 serve（systemd，User=p1）
                          │  单进程，axum 0.7
                          ▼
                    /var/lib/p1/p1.db（SQLite，单文件）
                          │
                    /var/backups/p1/p1-*.db.gz（每日备份）
```

### 1.2 假设（设计文档未规定，按最小可用原则取值）

| 假设 | 取值 | 依据 |
|---|---|---|
| 监听地址 | `127.0.0.1:8080` | `src/main.rs` 默认值；只允许反代访问 |
| 数据库路径 | `/var/lib/p1/p1.db` | 与 systemd `ReadWritePaths` 一致 |
| 运行用户 | `p1`（系统用户，无登录 shell） | 最小权限 |
| 并发 | 单实例（`SqlitePoolOptions::max_connections(1)`） | `src/main.rs` 已固定为 1 连接 |
| 数据规模 | 单批 ≤ 10 万条，内存 < 512 MB | 设计文档 9.3 性能基线 |
| 域名 | `p1.example.internal` | 占位，部署时替换 |
| 证书 | 内部 CA 或 ACME 签发，`/etc/nginx/tls/p1.{crt,key}` | 占位路径 |

### 1.3 交付文件清单

```
deploy/
├── p1.service              # systemd 主服务（沙箱 + 资源上限）
├── p1-backup.service       # 备份 oneshot
├── p1-backup.timer         # 每日 02:30 触发
├── install.sh              # 首次部署（建用户/目录/装二进制/启服务）
├── backup.sh               # 在线备份 + 校验 + 压缩 + 清理
├── restore.sh              # 恢复（支持 DRILL=1 演练模式）
├── healthcheck.sh          # 存活探针 + Prometheus textfile 指标
├── nginx-p1.conf           # TLS 反代 + 限流 + 安全头
├── nginx-p1-proxy.conf     # 反代公共片段
└── alerts.yml              # Prometheus 告警规则（9 条）
```

---

## 2. 部署步骤

### 2.1 前置检查（在目标机执行）

```bash
# 1) 系统与依赖
cat /etc/os-release | head -2
sqlite3 --version            # 需 >= 3.35（.backup 与 WAL 支持）
nginx -v
systemctl --version | head -1

# 2) 端口占用（8080 必须空闲，443 由 Nginx 占用）
ss -lntp | grep -E ':(8080|443)\b' || echo "ports free"

# 3) 磁盘（数据库 + 14 天备份，建议 >= 20 GB 可用）
df -h /var/lib /var/backups

# 4) 时间同步（审计时间戳依赖外部注入，主机时钟需准确）
timedatectl status | grep -E 'System clock|NTP'
```

### 2.2 构建（在构建机，需 Rust stable）

```bash
cd p1-data-governance
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test                       # 基线：121 passed / 0 failed
cargo build --release            # 产出 target/release/p1
file target/release/p1           # 确认是静态/动态链接的 ELF
sha256sum target/release/p1 > p1.sha256
```

> 本次实跑：`cargo build --release` 成功（3m02s），二进制 `target/release/p1`。

### 2.3 安装（在目标机，root）

```bash
# 1) 拷贝产物
scp target/release/p1 root@host:/tmp/p1
scp -r deploy root@host:/opt/p1-src/deploy

# 2) 执行安装脚本（幂等）
cd /opt/p1-src
sudo bash deploy/install.sh /tmp/p1
```

`install.sh` 做的事（按顺序）：

1. 创建系统用户 `p1`（`--system --no-create-home --shell /usr/sbin/nologin`）
2. 创建目录：`/opt/p1/bin`（0750 root:p1）、`/var/lib/p1`、`/var/backups/p1`、`/var/log/p1`（0750 p1:p1）
3. 原子替换二进制：`install -m 0750` 到 `p1.new` 后 `mv -f`（避免覆盖正在执行的 inode）
4. 若数据库已存在，收紧为 `0640 p1:p1`
5. 安装 unit 与脚本，`systemctl daemon-reload`，`enable --now p1.service` 与 `p1-backup.timer`
6. 打印 `systemctl status` 前 12 行

### 2.4 配置 Nginx

```bash
# 1) 证书（示例：内部 CA；生产建议 ACME）
sudo install -d -m 0750 /etc/nginx/tls
sudo cp p1.crt /etc/nginx/tls/p1.crt
sudo cp p1.key /etc/nginx/tls/p1.key
sudo chmod 0600 /etc/nginx/tls/p1.key

# 2) 反代片段与站点配置
sudo install -d -m 0755 /etc/nginx/snippets
sudo cp deploy/nginx-p1-proxy.conf /etc/nginx/snippets/p1-proxy.conf
sudo cp deploy/nginx-p1.conf /etc/nginx/conf.d/p1.conf
# 替换占位域名
sudo sed -i 's/p1\.example\.internal/你的域名/g' /etc/nginx/conf.d/p1.conf

# 3) 日志格式（写入 http 块）
sudo tee /etc/nginx/conf.d/p1-log.conf >/dev/null <<'EOF'
log_format p1_fmt '$remote_addr - $remote_user [$time_local] "$request" '
                  '$status $body_bytes_sent "$http_referer" "$http_user_agent" '
                  'rt=$request_time urt=$upstream_response_time';
EOF

# 4) 语法检查 + 重载
sudo nginx -t && sudo systemctl reload nginx
```

> **静态检查，未在本环境实测**：本沙箱无 systemd 与 Nginx，`nginx -t` 需在目标机执行。

### 2.5 防火墙（只开 443）

```bash
# ufw（Ubuntu）
sudo ufw default deny incoming
sudo ufw allow 22/tcp comment 'ssh'
sudo ufw allow 443/tcp comment 'p1 https'
sudo ufw --force enable
sudo ufw status verbose

# firewalld（RHEL 系）
sudo firewall-cmd --permanent --add-service=https
sudo firewall-cmd --permanent --remove-service=http
sudo firewall-cmd --reload
```

**8080 不得对外**：`p1.service` 已绑定 `127.0.0.1`，防火墙再兜一层。

### 2.6 部署后验证

```bash
# 1) 服务状态
systemctl is-active p1.service
journalctl -u p1 -n 20 --no-pager

# 2) 本机探针（应为 200 / 401）
curl -s -o /dev/null -w 'admin=%{http_code}\n' http://127.0.0.1:8080/admin
curl -s -o /dev/null -w 'me=%{http_code}\n'    http://127.0.0.1:8080/api/me

# 3) 经 Nginx（应为 200 / 401，且带 HSTS）
curl -sI https://你的域名/admin | grep -iE 'HTTP/|strict-transport|x-frame|content-security'
curl -s -o /dev/null -w 'me=%{http_code}\n' https://你的域名/api/me

# 4) 直连 8080 应被拒绝（从外部机器）
curl -m 3 http://host:8080/admin || echo "8080 不可达（符合预期）"

# 5) 登录 + 会话 Cookie 属性
curl -s -i -X POST https://你的域名/api/login \
  -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"<新口令>"}' | grep -i 'set-cookie'
```

---

## 3. 监控与告警

### 3.1 观测点（设计文档 9.5 的三个观测点）

| 观测点 | 位置 | 采集方式 |
|---|---|---|
| `QualityReport::summary()` 固定格式行 | 应用日志（journald） | `journalctl -u p1 -o cat \| grep '^p1 '` |
| `audit_record.correlation_id` 串联 | SQLite `audit_record` | 定时 SQL 导出指标 |
| `event_outbox` 投递状态 | SQLite `event_outbox` | 定时 SQL 导出指标 |

> 设计文档 9.5 明确"本期不引入外部监控"，因此**不修改业务代码**，用外部探针 + textfile collector 补齐。

### 3.2 存活探针（无 `/health` 端点时的替代）

已确认 `src/web/routes.rs` 无 health 路由。用两个既有端点组合判断：

| 探针 | 期望 | 含义 |
|---|---|---|
| `GET /admin` | 200 | 进程存活、静态资源可读 |
| `GET /api/me`（未带 Cookie） | 401 | 路由与鉴权中间件正常 |

两者同时满足才判定 `p1_up=1`。`healthcheck.sh` 已实现，输出：

```
p1_up 1
p1_probe_ok{probe="admin"} 1
p1_probe_ok{probe="api_me_unauth"} 1
p1_db_present 1
p1_db_size_bytes 163840
p1_disk_used_percent 33
p1_backup_age_hours 0
p1_backup_fresh 1
```

### 3.3 部署 healthcheck（每 60 秒）

```bash
# 1) 安装脚本（install.sh 已装到 /opt/p1/bin/p1-healthcheck.sh）
sudo install -m 0750 -o root -g p1 deploy/healthcheck.sh /opt/p1/bin/p1-healthcheck.sh

# 2) systemd timer（每 60 秒）
sudo tee /etc/systemd/system/p1-healthcheck.service >/dev/null <<'EOF'
[Unit]
Description=P1 存活探针
[Service]
Type=oneshot
User=p1
Environment=BASE_URL=http://127.0.0.1:8080
Environment=DB=/var/lib/p1/p1.db
Environment=BACKUP_DIR=/var/backups/p1
Environment=TEXTFILE_DIR=/var/lib/node_exporter/textfile_collector
ExecStart=/opt/p1/bin/p1-healthcheck.sh
EOF

sudo tee /etc/systemd/system/p1-healthcheck.timer >/dev/null <<'EOF'
[Unit]
Description=P1 探针每 60 秒
[Timer]
OnBootSec=30s
OnUnitActiveSec=60s
AccuracySec=5s
[Install]
WantedBy=timers.target
EOF

sudo systemctl daemon-reload
sudo systemctl enable --now p1-healthcheck.timer
```

> 注意：`healthcheck.sh` 退出码 1 表示异常，systemd 会记为 failed，可在 `systemctl --failed` 看到。

### 3.4 Prometheus 抓取与告警

```yaml
# /etc/prometheus/prometheus.yml 片段
scrape_configs:
  - job_name: node
    static_configs:
      - targets: ['127.0.0.1:9100']   # node_exporter --collector.textfile.directory=/var/lib/node_exporter/textfile_collector

rule_files:
  - /etc/prometheus/rules/p1-alerts.yml
```

```bash
sudo install -d -m 0755 /etc/prometheus/rules
sudo cp deploy/alerts.yml /etc/prometheus/rules/p1-alerts.yml
promtool check rules /etc/prometheus/rules/p1-alerts.yml
sudo systemctl reload prometheus
```

### 3.5 告警规则（9 条，`deploy/alerts.yml`）

| 告警 | 表达式 | 阈值 | 级别 |
|---|---|---|---|
| `P1ServiceDown` | `p1_up == 0` | 2m | critical |
| `P1ProbeFailing` | `p1_probe_ok == 0` | 5m | warning |
| `P1BackupStale` | `p1_backup_age_hours > 26 or p1_backup_fresh == 0` | 10m | critical |
| `P1DiskHigh` | `p1_disk_used_percent > 85` | 10m | warning |
| `P1DiskCritical` | `p1_disk_used_percent > 95` | 5m | critical |
| `P1DatabaseMissing` | `p1_db_present == 0` | 1m | critical |
| `P1Http5xxSpike` | `sum(rate(nginx_http_requests_total{status=~"5.."}[5m])) > 0.5` | 5m | warning |
| `P1DenyAuditSpike` | `increase(p1_audit_deny_total[10m]) > 20` | 5m | warning |
| `P1LoginFailureSpike` | `sum(rate(nginx_http_requests_total{uri="/api/login",status=~"401\|429"}[5m])) > 0.2` | 5m | warning |

> `P1Http5xxSpike` / `P1LoginFailureSpike` 依赖 `nginx-prometheus-exporter`（或日志导出）；`P1DenyAuditSpike` 依赖 `p1_audit_deny_total` 指标，需按下节 SQL 定时导出。

### 3.6 审计与事件指标导出（可选，补齐 deny 告警）

```bash
# 每 5 分钟导出一次 deny 计数到 textfile
sudo tee /opt/p1/bin/p1-audit-metrics.sh >/dev/null <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
DB=/var/lib/p1/p1.db
OUT=/var/lib/node_exporter/textfile_collector/p1_audit.prom
DENY=$(sqlite3 "$DB" "SELECT count(*) FROM audit_record WHERE action='deny';")
OPEN=$(sqlite3 "$DB" "SELECT count(*) FROM issue_ticket WHERE status NOT IN ('closed');")
EVENTS=$(sqlite3 "$DB" "SELECT count(*) FROM event_outbox;")
{
  echo "# TYPE p1_audit_deny_total counter"
  echo "p1_audit_deny_total $DENY"
  echo "# TYPE p1_ticket_open gauge"
  echo "p1_ticket_open $OPEN"
  echo "# TYPE p1_event_outbox_total gauge"
  echo "p1_event_outbox_total $EVENTS"
} > "$OUT.tmp" && mv "$OUT.tmp" "$OUT"
EOF
sudo chmod 0750 /opt/p1/bin/p1-audit-metrics.sh
```

### 3.7 日志采集

```bash
# 应用日志（journald，只含掩码值/字段名）
journalctl -u p1 -o cat --since '1 hour ago' | grep '^p1 '

# 审计日志（SQLite，无 value 列）
sqlite3 /var/lib/p1/p1.db \
  "SELECT audit_id, correlation_id, actor, action, target, at
   FROM audit_record ORDER BY audit_id DESC LIMIT 50;"

# 越权拒绝
sqlite3 /var/lib/p1/p1.db \
  "SELECT actor, count(*) FROM audit_record WHERE action='deny' GROUP BY actor;"

# 事件投递
sqlite3 /var/lib/p1/p1.db \
  "SELECT event_id, occurred_at, correlation_id, schema_version FROM event_outbox ORDER BY occurred_at DESC LIMIT 20;"
```

---

## 4. 备份与恢复

### 4.1 备份策略

| 项 | 取值 |
|---|---|
| 方式 | `sqlite3 .backup`（SQLite 在线备份 API，不锁库、不中断服务） |
| 频率 | 每日 02:30（`p1-backup.timer`，随机延迟 15 分钟） |
| 保留 | 14 天（`KEEP_DAYS`） |
| 校验 | 备份文件 `PRAGMA integrity_check` + `sha256sum` |
| 压缩 | `gzip -9` |
| 位置 | `/var/backups/p1/p1-YYYYmmdd-HHMMSS.db.gz` |
| RPO | ≤ 24 小时（每日备份）；如需更低，可改为每小时 |
| RTO | 分钟级（停服 → 替换 → 启服，单文件） |

### 4.2 手动备份

```bash
sudo -u p1 DB=/var/lib/p1/p1.db BACKUP_DIR=/var/backups/p1 \
  /opt/p1/bin/p1-backup.sh
ls -lh /var/backups/p1/ | tail -5
```

### 4.3 恢复演练（不动生产库，建议每月一次）

```bash
B=$(ls -t /var/backups/p1/p1-*.db.gz | head -1)
sudo -u p1 DB=/var/lib/p1/p1.db BACKUP="$B" DRILL=1 \
  /opt/p1/bin/p1-restore.sh
```

演练输出应包含 `sha256 OK`、`integrity_check=ok`、`tables=17`。

### 4.4 正式恢复（高风险）

**影响范围**：服务中断（预计 < 1 分钟）；恢复点之后的数据丢失（RPO 内）。
**前置检查**：确认备份文件时间点、确认已有一份当前库副本（脚本会自动留 `pre-restore-*`）。
**回滚方案**：脚本会打印回滚命令，形如：

```bash
systemctl stop p1.service && cp /var/lib/p1/p1.db.pre-restore-<时间> /var/lib/p1/p1.db && systemctl start p1.service
```

执行：

```bash
B=/var/backups/p1/p1-20261228-023000.db.gz
sudo DB=/var/lib/p1/p1.db BACKUP="$B" /opt/p1/bin/p1-restore.sh
systemctl is-active p1.service
curl -s -o /dev/null -w 'admin=%{http_code}\n' http://127.0.0.1:8080/admin
```

### 4.5 异地/离线副本（建议）

```bash
# 每日备份后同步到异地（示例：rsync over SSH）
rsync -az --delete /var/backups/p1/ backup@offsite:/backups/p1/
# 或对象存储
aws s3 sync /var/backups/p1/ s3://your-bucket/p1-backups/ --storage-class STANDARD_IA
```

> 备份文件含业务数据（已掩码字段仍属敏感），**异地副本必须加密**：`gpg --encrypt --recipient ops@example.com` 或使用带 SSE 的对象存储。

---

## 5. 安全加固

### 5.1 必须做：替换种子口令（最高优先级）

`src/web/auth.rs` 的 `SEED_USERS` 是固定常量，`p1 serve` 启动时幂等写入 6 个账号：

| 用户名 | 初始口令 | 角色 | max_level |
|---|---|---|---|
| admin | admin123 | admin | L4 |
| owner | owner123 | data_owner | L4 |
| engineer | engineer123 | data_engineer | L3 |
| analyst | analyst123 | analyst | L2 |
| auditor | auditor123 | auditor | L2 |
| compliance | compliance123 | compliance | L3 |

**替换方法**（不改代码，直接改库；口令散列格式 `sha256(salt + ":" + password)`，存为 `salt$hex`）：

```bash
# 1) 停服（避免并发写）
sudo systemctl stop p1.service

# 2) 生成新口令散列并更新（示例：admin）
NEW_PW='<强口令>'
SALT="$(openssl rand -hex 8)"
HASH="$(printf '%s:%s' "$SALT" "$NEW_PW" | sha256sum | cut -d' ' -f1)"
sudo -u p1 sqlite3 /var/lib/p1/p1.db \
  "UPDATE app_user SET password_hash='${SALT}\$${HASH}' WHERE username='admin';"

# 3) 逐个替换其余 5 个账号（同上，改 username）
# 4) 启服并验证旧口令失效
sudo systemctl start p1.service
curl -s -o /dev/null -w '%{http_code}\n' -X POST http://127.0.0.1:8080/api/login \
  -H 'Content-Type: application/json' -d '{"username":"admin","password":"admin123"}'
# 期望 401
```

> 更彻底的做法：在 `src/web/auth.rs` 中把 `SEED_USERS` 改为从环境变量读取，或首次启动后删除种子账号。**本次未改业务代码**，按运维手段处理。

### 5.2 会话与 Cookie

现状（`src/web/auth.rs:243`）：

```
p1_session=<token>; Path=/; HttpOnly; SameSite=Lax; Max-Age=28800
```

- 已有：`HttpOnly`、`SameSite=Lax`、8 小时过期
- **缺失：`Secure` 属性**（代码未加）。在 HTTPS 反代下，建议在 Nginx 层补：

```nginx
# 在 nginx-p1.conf 的 server 块内
proxy_cookie_flags p1_session secure httponly samesite=lax;
```

> `proxy_cookie_flags` 需 Nginx ≥ 1.19.3。若版本较低，升级 Nginx 或在应用层加 `Secure`（需改代码，本次未做）。

### 5.3 进程与文件权限

| 对象 | 权限 | 说明 |
|---|---|---|
| `/opt/p1/bin/p1` | 0750 root:p1 | 仅 p1 组可执行 |
| `/var/lib/p1/p1.db` | 0640 p1:p1 | 仅属主可写 |
| `/var/backups/p1/*.gz` | 0640 p1:p1 | 备份不可被其他用户读 |
| `/etc/nginx/tls/p1.key` | 0600 root:root | 私钥 |
| systemd 沙箱 | `ProtectSystem=strict`、`NoNewPrivileges`、`PrivateTmp`、`CapabilityBoundingSet=` | 见 `p1.service` |

### 5.4 网络暴露面

- 只开 443（Nginx）；22 仅限运维网段
- 8080 绑定 `127.0.0.1`，外部不可达
- Nginx 只放行 `/admin`、`/admin/*`、`/api/*`，其余 `return 404`
- `/api/login` 限流 5 次/分钟/IP（`limit_req zone=p1_login`），超限 429

### 5.5 日志脱敏与泄露抽查

设计文档 9.4 要求"日志、错误信息、事件载荷、审计记录、导出文件五处必须掩码"。运维侧抽查：

```bash
# 1) 应用日志不得出现原始手机号/身份证
journalctl -u p1 -o cat --since '24 hours ago' \
  | grep -Eo '1[3-9][0-9]{9}|[0-9]{17}[0-9Xx]' | head -5
# 期望：无输出

# 2) 审计表无 value 列（结构保证）
sqlite3 /var/lib/p1/p1.db "PRAGMA table_info(audit_record);" | grep -i value
# 期望：无输出

# 3) 复用测试阶段的泄露扫描脚本
bash scripts/leak_scan.sh /var/lib/p1/p1.db /tmp/p1.log
# 期望：p1 audit leaks=0
```

### 5.6 补丁与漏洞管理

```bash
# 每月：系统补丁
sudo apt update && sudo apt list --upgradable
sudo apt upgrade -y

# 每季度：Rust 依赖审计（在构建机）
cargo install cargo-audit --locked
cargo audit

# 证书到期检查（提前 30 天告警）
openssl x509 -in /etc/nginx/tls/p1.crt -noout -enddate
```

### 5.7 审计日志保留

`audit_record` 与 `event_outbox` 为长期表（设计文档 2.1 持久化边界）。建议：

```bash
# 每月导出归档（不删除原表）
sqlite3 /var/lib/p1/p1.db \
  ".mode csv" ".headers on" \
  ".output /var/backups/p1/audit-$(date +%Y%m).csv" \
  "SELECT * FROM audit_record WHERE at < date('now','-30 day');"
```

---

## 6. 验收与验证步骤（本次实跑输出）

> 以下输出均为 2026-12-27 在本沙箱实跑所得。环境：Debian 12，Rust stable，sqlite3 3.40.1，`p1 serve` 监听 `127.0.0.1:18080`（测试端口）。

### 6.1 构建与基线测试

```
$ cargo build --release
    Finished `release` profile [optimized] target(s) in 3m 02s
```

上游测试基线：`cargo test` → 121 passed / 0 failed（109 单元 + 8 集成 + 4 对抗）。

### 6.2 脚本语法检查

```
$ for f in deploy/*.sh; do bash -n "$f" && echo "OK $f"; done
OK deploy/backup.sh
OK deploy/healthcheck.sh
OK deploy/install.sh
OK deploy/restore.sh
```

### 6.3 告警规则 YAML 解析

```
$ python3 -c "import yaml; d=yaml.safe_load(open('deploy/alerts.yml')); print('groups=',len(d['groups']),'rules=',len(d['groups'][0]['rules']))"
groups= 1 rules= 9
['P1ServiceDown', 'P1ProbeFailing', 'P1BackupStale', 'P1DiskHigh', 'P1DiskCritical', 'P1DatabaseMissing', 'P1Http5xxSpike', 'P1DenyAuditSpike', 'P1LoginFailureSpike']
```

### 6.4 在线备份

```
$ DB=/tmp/p1run/p1.db BACKUP_DIR=/tmp/p1run/backups bash deploy/backup.sh
[backup] 备份 /tmp/p1run/p1.db → /tmp/p1run/backups/p1-20261227-173819.db
[backup] integrity_check=ok
[backup] 产出 p1-20261227-173819.db.gz (8.0K)
[backup] 完成
```

### 6.5 恢复演练（DRILL=1）

```
$ DB=/tmp/p1run/p1.db BACKUP=/tmp/p1run/backups/p1-20261227-173819.db.gz DRILL=1 bash deploy/restore.sh
[restore] 校验 sha256
p1-20261227-173819.db.gz: OK
[restore] 备份文件 integrity_check=ok
[restore] 演练模式：备份可恢复，未改动 /tmp/p1run/p1.db
tables=17
audit_rows=0
```

### 6.6 正式恢复流程（用假 systemctl 验证脚本逻辑）

```
$ PATH=/tmp/fakebin:$PATH DB=/tmp/p1run/p1-restore-target.db BACKUP=... bash deploy/restore.sh
[restore] 校验 sha256
p1-20261227-173819.db.gz: OK
[restore] 备份文件 integrity_check=ok
[restore] 保存当前库为回滚副本：/tmp/p1run/p1-restore-target.db.pre-restore-20261227-173856
[restore] 停止 p1.service
[fake systemctl] stop p1.service
[restore] 启动 p1.service
[fake systemctl] start p1.service
[restore] 恢复完成。回滚命令：systemctl stop p1.service && cp ... && systemctl start p1.service
exit=0
$ sqlite3 /tmp/p1run/p1-restore-target.db "PRAGMA integrity_check; SELECT count(*) FROM sqlite_master WHERE type='table';"
ok
17
```

### 6.7 存活探针与指标

```
$ curl -s -o /dev/null -w 'admin=%{http_code} ' http://127.0.0.1:18080/admin
admin=200
$ curl -s -o /dev/null -w 'me=%{http_code}\n' http://127.0.0.1:18080/api/me
me=401

$ BASE_URL=http://127.0.0.1:18080 DB=/tmp/p1run/p1.db BACKUP_DIR=/tmp/p1run/backups \
  TEXTFILE_DIR=/tmp/p1run bash deploy/healthcheck.sh
health_exit=0
p1_up 1
p1_probe_ok{probe="admin"} 1
p1_probe_ok{probe="api_me_unauth"} 1
p1_disk_used_percent 33
p1_backup_fresh 1
```

### 6.8 会话 Cookie 属性（实测）

```
$ curl -s -i -X POST http://127.0.0.1:18080/api/login \
  -H 'Content-Type: application/json' -d '{"username":"admin","password":"admin123"}'
HTTP/1.1 200 OK
set-cookie: p1_session=...; Path=/; HttpOnly; SameSite=Lax; Max-Age=28800
```

> 确认：`HttpOnly`、`SameSite=Lax`、8 小时过期；**无 `Secure`**（见 5.2 的 Nginx 补丁）。

### 6.9 未在本环境实测的项

| 项 | 原因 | 验证方式 |
|---|---|---|
| `systemctl` 启停、`p1.service` 沙箱项 | 沙箱无 systemd | 目标机 `systemd-analyze verify p1.service`、`systemctl status` |
| `nginx -t`、TLS 握手、限流 | 沙箱无 Nginx | 目标机 `nginx -t`、`curl -I https://...`、`ab` 压 `/api/login` 看 429 |
| Prometheus 规则加载 | 沙箱无 Prometheus | 目标机 `promtool check rules` |
| 种子口令替换后的登录 | 未改生产库 | 按 5.1 执行后 `curl` 验证旧口令 401 |

---

## 7. 回滚方案

### 7.1 部署回滚（二进制）

```bash
# 保留上一版二进制
sudo cp /opt/p1/bin/p1 /opt/p1/bin/p1.bak-$(date +%Y%m%d)
# 回滚
sudo systemctl stop p1.service
sudo cp /opt/p1/bin/p1.bak-<日期> /opt/p1/bin/p1
sudo systemctl start p1.service
```

### 7.2 数据库回滚

见 4.4：`restore.sh` 自动生成 `pre-restore-*` 副本，按打印的命令回滚。

### 7.3 Nginx 回滚

```bash
sudo cp /etc/nginx/conf.d/p1.conf.bak /etc/nginx/conf.d/p1.conf
sudo nginx -t && sudo systemctl reload nginx
```

### 7.4 变更窗口建议

- 首次部署：业务低峰（如 22:00—02:00），预留 1 小时
- 二进制升级：先在同版本测试库验证 `cargo test`，再灰度（单机场景下即"停服 30 秒替换"）
- 数据库迁移：`p1 serve` 启动自动执行 `CREATE TABLE IF NOT EXISTS`，无破坏性 DDL；升级前先做一次手动备份

---

## 8. 已知限制

1. **无 `/health`、`/metrics` 端点**：监控依赖外部探针 + textfile collector；如需原生指标需改 `src/web/routes.rs`（本次未改业务代码）。
2. **种子口令为固定常量**：`SEED_USERS` 硬编码，必须按 5.1 手工替换；`p1 serve` 每次启动会幂等补写缺失账号。
3. **Cookie 无 `Secure`**：需 Nginx `proxy_cookie_flags` 或改代码补齐。
4. **单实例**：`SqlitePoolOptions::max_connections(1)`，不支持多副本水平扩展；高可用依赖备份 + 快速恢复（RTO 分钟级）。
5. **备份为本地目录**：异地副本需额外配置（4.5），且必须加密。
6. **`p1 demo` 存在已知泄露缺陷**（DEFECT-02，测试阶段记录）：`p1 demo` 输出打印 `name` 原值；生产只运行 `p1 serve`，不执行 `p1 demo`。
7. **CSV 清洗缺陷**（DEFECT-01，Blocker）：`transactions/B1` 清洗后字段丢失，属业务代码缺陷，不在本次运维范围；上线前需开发修复并走基线变更评审。

---

## 9. 日常运维速查

```bash
# 服务
systemctl status p1.service
systemctl restart p1.service
journalctl -u p1 -f

# 备份
systemctl list-timers p1-backup.timer
systemctl start p1-backup.service
ls -lh /var/backups/p1/ | tail

# 探针
systemctl status p1-healthcheck.timer
cat /var/lib/node_exporter/textfile_collector/p1.prom

# 数据库
sqlite3 /var/lib/p1/p1.db "PRAGMA integrity_check;"
sqlite3 /var/lib/p1/p1.db "SELECT count(*) FROM audit_record;"
sqlite3 /var/lib/p1/p1.db "SELECT status, count(*) FROM issue_ticket GROUP BY status;"

# 磁盘
df -h /var/lib/p1 /var/backups/p1
du -sh /var/backups/p1
```

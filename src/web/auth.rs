//! web::auth · 账号、会话与角色中间件（T-81）
//!
//! 认证：本地账号 + 会话 Cookie（`HttpOnly`、`SameSite=Lax`）；角色取自 `DataRole` 枚举。
//! 不做 SSO / OIDC，不做多租户。
//!
//! 两张表（v1.1 新增，均不承载业务不变量）：
//! - `app_user(user_id, username, password_hash, role, org_scope, max_level)`
//! - `session(token, user_id, expires_at)`
//!
//! 会话可即时失效：登出即删 `session` 行。

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};

use crate::privacy::Classification;
use crate::publish::{AccessScope, DataRole};

/// 会话 Cookie 名。
pub const SESSION_COOKIE: &str = "p1_session";

/// 已登录用户（请求扩展）。
#[derive(Debug, Clone)]
pub struct CurrentUser {
    pub user_id: String,
    pub username: String,
    pub role: DataRole,
    pub org_scope: String,
    pub max_level: Classification,
}

impl CurrentUser {
    /// 该用户的数据访问范围（交给 `publish::authorize` 判定）。
    pub fn scope(&self) -> AccessScope {
        AccessScope::new(self.role, self.org_scope.clone(), self.max_level)
    }

    /// 是否允许发布 / 撤回（数据 Owner、管理员）。
    pub fn can_publish(&self) -> bool {
        self.role.can_publish()
    }

    /// 是否允许处理工单（数据 Owner、管理员）。
    pub fn can_handle_ticket(&self) -> bool {
        self.role.can_publish()
    }

    /// 是否允许接入批次（数据工程师、管理员）。
    pub fn can_ingest(&self) -> bool {
        matches!(self.role, DataRole::DataEngineer | DataRole::Admin)
    }

    /// 是否允许查看审计日志（管理员、审计角色）。
    pub fn can_audit(&self) -> bool {
        matches!(self.role, DataRole::Admin | DataRole::Auditor)
    }
}

/// 认证失败：未登录 401。
#[derive(Debug)]
pub struct Unauthorized;

impl IntoResponse for Unauthorized {
    fn into_response(self) -> Response {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "data": null,
                "error": { "code": "unauthorized", "message": "未登录或会话已过期" }
            })),
        )
            .into_response()
    }
}

/// 从请求扩展取当前用户；未登录返回 401。
#[axum::async_trait]
impl<S> FromRequestParts<S> for CurrentUser
where
    S: Send + Sync,
{
    type Rejection = Unauthorized;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<CurrentUser>()
            .cloned()
            .ok_or(Unauthorized)
    }
}

// ---------------------------------------------------------------------------
// 口令
// ---------------------------------------------------------------------------

/// 口令散列：`sha256(salt + ":" + password)`，存为 `salt$hex`。
/// 本期为本地账号的最小实现，不引入额外依赖；生产化应换 argon2/bcrypt。
pub fn hash_password(salt: &str, password: &str) -> String {
    let mut h = Sha256::new();
    h.update(salt.as_bytes());
    h.update(b":");
    h.update(password.as_bytes());
    format!("{salt}${}", hex::encode(h.finalize()))
}

/// 校验口令（定长比较，避免早退）。
pub fn verify_password(stored: &str, password: &str) -> bool {
    let Some((salt, expect)) = stored.split_once('$') else {
        return false;
    };
    let got = hash_password(salt, password);
    let got_hash = got.split_once('$').map(|(_, h)| h).unwrap_or("");
    let a = got_hash.as_bytes();
    let b = expect.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// 会话令牌：`sha256(user_id + ":" + at + ":" + nonce)` 的十六进制。
/// 时点由调用方注入（领域层不调用 now()）。
pub fn new_token(user_id: &str, at: &str, nonce: &str) -> String {
    let mut h = Sha256::new();
    h.update(user_id.as_bytes());
    h.update(b":");
    h.update(at.as_bytes());
    h.update(b":");
    h.update(nonce.as_bytes());
    hex::encode(h.finalize())
}

// ---------------------------------------------------------------------------
// 账号与会话读写
// ---------------------------------------------------------------------------

/// 按用户名取账号（含口令散列）。
pub async fn find_user_by_username(
    pool: &SqlitePool,
    username: &str,
) -> Result<Option<(CurrentUser, String)>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT user_id, username, password_hash, role, org_scope, max_level \
         FROM app_user WHERE username = ?",
    )
    .bind(username)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| {
        let role: String = r.get("role");
        let level: String = r.get("max_level");
        (
            CurrentUser {
                user_id: r.get("user_id"),
                username: r.get("username"),
                role: DataRole::parse(&role).unwrap_or(DataRole::Analyst),
                org_scope: r.get("org_scope"),
                max_level: Classification::parse(&level).unwrap_or(Classification::L2Internal),
            },
            r.get("password_hash"),
        )
    }))
}

/// 写一条会话。
pub async fn create_session(
    pool: &SqlitePool,
    token: &str,
    user_id: &str,
    expires_at: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO session (token, user_id, expires_at) VALUES (?, ?, ?)")
        .bind(token)
        .bind(user_id)
        .bind(expires_at)
        .execute(pool)
        .await?;
    Ok(())
}

/// 按令牌取会话对应的用户；过期或不存在返回 None。
pub async fn user_by_token(
    pool: &SqlitePool,
    token: &str,
    now: &str,
) -> Result<Option<CurrentUser>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT u.user_id, u.username, u.role, u.org_scope, u.max_level \
         FROM session s JOIN app_user u ON u.user_id = s.user_id \
         WHERE s.token = ? AND s.expires_at > ?",
    )
    .bind(token)
    .bind(now)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| {
        let role: String = r.get("role");
        let level: String = r.get("max_level");
        CurrentUser {
            user_id: r.get("user_id"),
            username: r.get("username"),
            role: DataRole::parse(&role).unwrap_or(DataRole::Analyst),
            org_scope: r.get("org_scope"),
            max_level: Classification::parse(&level).unwrap_or(Classification::L2Internal),
        }
    }))
}

/// 删除会话（登出即失效）。
pub async fn delete_session(pool: &SqlitePool, token: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM session WHERE token = ?")
        .bind(token)
        .execute(pool)
        .await?;
    Ok(())
}

/// 从 `Cookie` 头里取会话令牌。
pub fn token_from_cookie(cookie_header: Option<&str>) -> Option<String> {
    let raw = cookie_header?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix(&format!("{SESSION_COOKIE}=")) {
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// 构造 `Set-Cookie` 值：`HttpOnly`、`SameSite=Lax`、`Path=/`。
pub fn session_cookie(token: &str, max_age_secs: i64) -> String {
    format!("{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age_secs}")
}

/// 清除 Cookie 的 `Set-Cookie` 值。
pub fn clear_cookie() -> String {
    format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
}

/// 从请求头取 `Cookie`。
pub fn cookie_header(parts: &Parts) -> Option<&str> {
    parts
        .headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
}

// ---------------------------------------------------------------------------
// 种子账号
// ---------------------------------------------------------------------------

/// 种子账号：`(user_id, username, password, role, org_scope, max_level)`。
/// 固定常量表，不在运行时生成；口令为演示口令，生产化必须替换。
pub const SEED_USERS: &[(&str, &str, &str, &str, &str, &str)] = &[
    ("u-admin", "admin", "admin123", "admin", "ORG_HQ", "L4"),
    ("u-owner", "owner", "owner123", "data_owner", "ORG_HQ", "L4"),
    (
        "u-engineer",
        "engineer",
        "engineer123",
        "data_engineer",
        "ORG_HQ",
        "L3",
    ),
    (
        "u-analyst",
        "analyst",
        "analyst123",
        "analyst",
        "ORG_HQ",
        "L2",
    ),
    (
        "u-auditor",
        "auditor",
        "auditor123",
        "auditor",
        "ORG_HQ",
        "L2",
    ),
    (
        "u-compliance",
        "compliance",
        "compliance123",
        "compliance",
        "ORG_HQ",
        "L3",
    ),
];

/// 写入种子账号（幂等：已存在则跳过）。
pub async fn seed_users(pool: &SqlitePool) -> Result<usize, sqlx::Error> {
    let mut n = 0usize;
    for (user_id, username, password, role, org_scope, max_level) in SEED_USERS {
        let exists = sqlx::query("SELECT 1 FROM app_user WHERE username = ?")
            .bind(username)
            .fetch_optional(pool)
            .await?;
        if exists.is_some() {
            continue;
        }
        let hash = hash_password("p1-salt", password);
        sqlx::query(
            "INSERT INTO app_user (user_id, username, password_hash, role, org_scope, max_level) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(user_id)
        .bind(username)
        .bind(&hash)
        .bind(role)
        .bind(org_scope)
        .bind(max_level)
        .execute(pool)
        .await?;
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_hash_roundtrip() {
        let h = hash_password("s", "pw");
        assert!(verify_password(&h, "pw"));
        assert!(!verify_password(&h, "pw2"));
        assert!(!verify_password("garbage", "pw"));
    }

    #[test]
    fn cookie_parsing() {
        assert_eq!(
            token_from_cookie(Some("a=1; p1_session=abc; b=2")),
            Some("abc".to_string())
        );
        assert_eq!(token_from_cookie(Some("a=1")), None);
        assert_eq!(token_from_cookie(None), None);
    }

    #[test]
    fn cookie_flags() {
        let c = session_cookie("t", 3600);
        assert!(c.contains("HttpOnly"));
        assert!(c.contains("SameSite=Lax"));
        assert!(c.contains("Path=/"));
    }
}

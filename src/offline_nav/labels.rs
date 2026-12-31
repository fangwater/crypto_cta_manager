//! Notes shown on the NAV curve, such as a strategy or fee-rate change. They are
//! typed in by users and kept in this system's own PostgreSQL.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use std::path::Path;

pub const KINDS: [&str; 3] = ["strategy", "fee", "other"];
const MAX_TEXT: usize = 200;

#[derive(Debug, Serialize)]
pub struct Label {
    pub id: i64,
    pub source_id: String,
    pub ts_ms: i64,
    pub kind: String,
    pub text: String,
    pub created_by: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Draft {
    pub source_id: String,
    pub ts_ms: i64,
    pub kind: String,
    pub text: String,
}

impl Draft {
    /// Error texts are shown on the page.
    pub fn checked(mut self) -> Result<Self> {
        self.text = self.text.trim().to_string();
        ensure!(!self.text.is_empty(), "请填写标签内容");
        ensure!(
            self.text.chars().count() <= MAX_TEXT,
            "标签内容最多 {MAX_TEXT} 字"
        );
        ensure!(KINDS.contains(&self.kind.as_str()), "标签类型无效");
        // 2015 to 2100: anything else is a wrong unit or a typing mistake.
        ensure!(
            (1_420_070_400_000..4_102_444_800_000).contains(&self.ts_ms),
            "标签时间无效"
        );
        Ok(self)
    }
}

/// Connects on first use, so curves are served even while the database is down.
pub fn connect(socket: &Path) -> PgPool {
    let options = PgConnectOptions::new_without_pgpass()
        .socket(socket)
        .username("offline_nav")
        .database("offline_nav");
    PgPoolOptions::new()
        .max_connections(4)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect_lazy_with(options)
}

pub async fn list(pool: &PgPool, source_id: &str) -> Result<Vec<Label>> {
    let rows = sqlx::query(
        "SELECT id, source_id, ts_ms, kind, text, created_by FROM labels
         WHERE source_id = $1 ORDER BY ts_ms, id",
    )
    .bind(source_id)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(Label {
                id: row.try_get("id")?,
                source_id: row.try_get("source_id")?,
                ts_ms: row.try_get("ts_ms")?,
                kind: row.try_get("kind")?,
                text: row.try_get("text")?,
                created_by: row.try_get("created_by")?,
            })
        })
        .collect()
}

pub async fn add(pool: &PgPool, draft: &Draft, user: &str) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO labels (source_id, ts_ms, kind, text, created_by)
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(&draft.source_id)
    .bind(draft.ts_ms)
    .bind(&draft.kind)
    .bind(&draft.text)
    .bind(user)
    .fetch_one(pool)
    .await?)
}

/// False when the label does not exist on that account.
pub async fn change(pool: &PgPool, id: i64, draft: &Draft) -> Result<bool> {
    let done = sqlx::query(
        "UPDATE labels SET ts_ms = $3, kind = $4, text = $5, updated_at = now()
         WHERE id = $1 AND source_id = $2",
    )
    .bind(id)
    .bind(&draft.source_id)
    .bind(draft.ts_ms)
    .bind(&draft.kind)
    .bind(&draft.text)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

pub async fn remove(pool: &PgPool, id: i64) -> Result<bool> {
    let done = sqlx::query("DELETE FROM labels WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() == 1)
}

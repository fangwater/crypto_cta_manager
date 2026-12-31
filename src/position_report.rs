//! Opt-in daily position report of an account: symbol, quantity and one-minute
//! close at 08:00 Shanghai time, kept in PostgreSQL.
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use sqlx::PgPool;

const DAY_MS: i64 = 86_400_000;

/// 08:00 in Shanghai is midnight UTC.
pub fn latest_due(now_ms: i64) -> i64 {
    now_ms.div_euclid(DAY_MS) * DAY_MS
}

pub fn next_due(report_ms: i64) -> i64 {
    report_ms + DAY_MS
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Settings {
    pub enabled: bool,
    /// Next report to be made; it may lie in the past while it is retried.
    pub next_report_ms: Option<i64>,
    pub last_report_ms: Option<i64>,
    pub last_position_count: Option<i32>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Position {
    pub symbol: String,
    pub quantity: f64,
    pub price: f64,
}

/// One stored line; `report_time` is Shanghai wall-clock time.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Row {
    pub account: String,
    pub report_time: String,
    pub symbol: String,
    pub quantity: f64,
    pub price: f64,
}

pub async fn settings(pool: &PgPool, source_id: &str) -> Result<Settings> {
    type Stored = (bool, i64, Option<i64>, Option<i32>, Option<String>);
    let row: Option<Stored> = sqlx::query_as(
        "SELECT enabled, next_report_ms, last_report_ms, last_position_count, last_error
         FROM cta_position_report_settings WHERE source_id = $1",
    )
    .bind(source_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map_or_else(Settings::default, |row| Settings {
        enabled: row.0,
        next_report_ms: Some(row.1),
        last_report_ms: row.2,
        last_position_count: row.3,
        last_error: row.4,
    }))
}

/// Turning it on starts with the most recent 08:00. Days spent switched off are
/// not filled in, and a stored report is never made again.
pub async fn set_enabled(
    pool: &PgPool,
    source_id: &str,
    enabled: bool,
    user_id: i64,
    now_ms: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO cta_position_report_settings AS s
             (source_id, enabled, next_report_ms, updated_by, updated_at)
         VALUES ($1, $2, $3, $4, now())
         ON CONFLICT (source_id) DO UPDATE SET
             next_report_ms = CASE WHEN EXCLUDED.enabled AND NOT s.enabled
                 THEN GREATEST(EXCLUDED.next_report_ms, s.last_report_ms + $5)
                 ELSE s.next_report_ms END,
             last_error = CASE WHEN EXCLUDED.enabled THEN s.last_error END,
             enabled = EXCLUDED.enabled, updated_by = EXCLUDED.updated_by, updated_at = now()",
    )
    .bind(source_id)
    .bind(enabled)
    .bind(latest_due(now_ms))
    .bind(user_id)
    .bind(DAY_MS)
    .execute(pool)
    .await?;
    Ok(())
}

/// Enabled accounts whose next report time has passed.
pub async fn due(pool: &PgPool, now_ms: i64) -> Result<Vec<(String, i64)>> {
    Ok(sqlx::query_as(
        "SELECT source_id, next_report_ms FROM cta_position_report_settings
         WHERE enabled AND next_report_ms <= $1 ORDER BY next_report_ms, source_id",
    )
    .bind(now_ms)
    .fetch_all(pool)
    .await?)
}

/// Store one complete report and move on to the next day. Returns false when the
/// report was switched off or made elsewhere meanwhile.
pub async fn save(
    pool: &PgPool,
    source_id: &str,
    account: &str,
    report_ms: i64,
    positions: &[Position],
) -> Result<bool> {
    ensure!(
        latest_due(report_ms) == report_ms,
        "report time is not 08:00"
    );
    ensure!(
        positions
            .iter()
            .all(|p| p.quantity.is_finite() && p.price.is_finite() && p.price > 0.0),
        "invalid position or price"
    );
    let mut tx = pool.begin().await?;
    let moved = sqlx::query(
        "UPDATE cta_position_report_settings
         SET next_report_ms = $3, last_report_ms = $2, last_position_count = $4, last_error = NULL
         WHERE source_id = $1 AND enabled AND next_report_ms = $2",
    )
    .bind(source_id)
    .bind(report_ms)
    .bind(next_due(report_ms))
    .bind(i32::try_from(positions.len())?)
    .execute(&mut *tx)
    .await?;
    if moved.rows_affected() == 0 {
        return Ok(false);
    }
    for p in positions {
        sqlx::query(
            "INSERT INTO cta_position_reports
                 (source_id, account, report_time, symbol, quantity, price)
             VALUES ($1, $2, to_timestamp($3::double precision / 1000) AT TIME ZONE 'Asia/Shanghai',
                     $4, $5, $6)",
        )
        .bind(source_id)
        .bind(account)
        .bind(report_ms as f64)
        .bind(&p.symbol)
        .bind(p.quantity)
        .bind(p.price)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("store position report of {source_id}"))?;
    }
    tx.commit().await?;
    Ok(true)
}

pub async fn record_error(pool: &PgPool, source_id: &str, error: &str) -> Result<()> {
    sqlx::query("UPDATE cta_position_report_settings SET last_error = $2 WHERE source_id = $1")
        .bind(source_id)
        .bind(error)
        .execute(pool)
        .await?;
    Ok(())
}

/// Stored lines of the inclusive Shanghai dates `YYYY-MM-DD`; no dates mean all.
pub async fn rows(
    pool: &PgPool,
    source_id: &str,
    start: Option<&str>,
    end: Option<&str>,
) -> Result<Vec<Row>> {
    let rows: Vec<(String, String, String, f64, f64)> = sqlx::query_as(
        "SELECT account, to_char(report_time, 'YYYY-MM-DD HH24:MI:SS') AS report_time,
                symbol, quantity, price
         FROM cta_position_reports
         WHERE source_id = $1 AND report_time >= COALESCE($2::text::date, '-infinity')
           AND report_time < COALESCE($3::text::date + 1, 'infinity')
         ORDER BY cta_position_reports.report_time, symbol",
    )
    .bind(source_id)
    .bind(start)
    .bind(end)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(account, report_time, symbol, quantity, price)| Row {
            account,
            report_time,
            symbol,
            quantity,
            price,
        })
        .collect())
}

/// The five requested columns, readable by Excel without an import dialog.
pub fn csv(rows: &[Row]) -> String {
    let mut text = String::from("\u{feff}账户,时间,币种,数量,价格\r\n");
    for row in rows {
        // A leading apostrophe keeps a spreadsheet from running a name as a formula.
        let formula = row.account.starts_with(['=', '+', '-', '@', '\t', '\r']);
        let account = format!("{}{}", if formula { "'" } else { "" }, row.account);
        text += &format!(
            "\"{}\",{},{},{},{}\r\n",
            account.replace('"', "\"\""),
            row.report_time,
            row.symbol,
            row.quantity,
            row.price
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_are_due_at_eight_in_shanghai() {
        let eight = 1_798_675_200_000; // 2026-12-31 08:00:00 +08:00
        assert_eq!(latest_due(eight - 1), eight - DAY_MS);
        assert_eq!(latest_due(eight), eight);
        assert_eq!(latest_due(eight + DAY_MS - 1), eight);
    }

    #[test]
    fn csv_has_the_five_columns_and_plain_numbers() {
        let row = |account: &str, quantity, price| Row {
            account: account.into(),
            report_time: "2026-12-31 08:00:00".into(),
            symbol: "BTCUSDT".into(),
            quantity,
            price,
        };
        assert_eq!(
            csv(&[
                row("dzynova", -0.00000012, 93_000.1),
                row("=a\"b", 1e9, 0.5)
            ]),
            "\u{feff}账户,时间,币种,数量,价格\r\n\
             \"dzynova\",2026-12-31 08:00:00,BTCUSDT,-0.00000012,93000.1\r\n\
             \"'=a\"\"b\",2026-12-31 08:00:00,BTCUSDT,1000000000,0.5\r\n"
        );
    }
}

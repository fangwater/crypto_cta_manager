//! Final CNY statement receipts. The external collector verifies the printed investor;
//! this module validates receipts, archives per-day revisions and matches fee evidence.
use super::nav::{Fill, Offset, Side};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, types::Json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Amounts {
    pub opening: i64,
    pub closing: i64,
    pub equity: i64,
    pub net_cash: i64,
    pub close_pnl: i64,
    pub position_pnl: i64,
    pub commission: i64,
    pub margin: i64,
    pub available: i64,
}
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Interest,
    FeeRebate,
    Capital,
    Unclassified,
}
#[derive(Debug, Serialize)]
pub struct IncomeDay {
    pub trading_day: String,
    pub posting_us: i64,
    pub interest_cny: f64,
    pub fee_rebate_cny: f64,
}
#[derive(Debug, Serialize)]
pub struct IncomeSummary {
    pub interest_cny: Option<f64>,
    pub fee_rebate_cny: Option<f64>,
    pub days: Vec<IncomeDay>,
    pub missing_weekdays: Vec<String>,
    pub unclassified_days: Vec<String>,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Transfer {
    pub kind: Kind,
    pub deposit: i64,
    pub withdrawal: i64,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Fee {
    venue: String,
    symbol: String,
    trade_id: String,
    side: Side,
    offset: Offset,
    price: f64,
    lots: i64,
    fee: i64,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub source_id: String,
    pub trading_day: String,
    pub currency: String,
    pub sha256: String,
    pub queried_us: i64,
    pub amounts: Amounts,
    pub transfers: Vec<Transfer>,
    pub fees: Vec<Fee>,
}
fn trade_id(id: &str) -> &str {
    let id = id.trim();
    if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
        let trimmed = id.trim_start_matches('0');
        if trimmed.is_empty() { "0" } else { trimmed }
    } else {
        id
    }
}
// CZCE's settlement number is YYYYMMDD + a ten-digit trade sequence; the CTP
// execution callback carries the sequence. Keep the full number in the receipt.
fn match_id<'a>(venue: &str, day: &str, id: &'a str) -> &'a str {
    let v = id.trim();
    if venue == "CZCE"
        && v.len() == 18
        && v.starts_with(day)
        && v.bytes().all(|b| b.is_ascii_digit())
    {
        trade_id(&v[8..])
    } else {
        trade_id(v)
    }
}
pub fn cny(fen: i64) -> f64 {
    fen as f64 / 100.0
}
impl Receipt {
    pub fn validate(&self, id: &str, day: &str) -> Result<()> {
        super::reference::valid_day(day)?;
        ensure!(
            self.source_id == id && self.trading_day == day && self.currency == "CNY",
            "账户、交易日或币种不匹配"
        );
        ensure!(
            self.sha256.len() == 64
                && self.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                && self.queried_us > 0
                && self.queried_us <= super::now_us() + 60_000_000
                && self.queried_us >= self.posting_us()?,
            "结算凭证或查询时刻无效"
        );
        let a = &self.amounts;
        ensure!(
            [
                a.opening,
                a.closing,
                a.equity,
                a.net_cash,
                a.close_pnl,
                a.position_pnl,
                a.commission,
                a.margin,
                a.available
            ]
            .iter()
            .all(|x| x.unsigned_abs() < 1_u64 << 52),
            "结算金额超出范围"
        );
        ensure!(
            a.equity == a.closing
                && a.opening + a.net_cash + a.close_pnl + a.position_pnl - a.commission
                    == a.closing,
            "结存与资金项目不符"
        );
        let mut keys = BTreeSet::new();
        for fee in &self.fees {
            super::validate_market(&format!("{}:{}", fee.venue, fee.symbol))?;
            ensure!(
                fee.price.is_finite()
                    && fee.price > 0.0
                    && fee.lots > 0
                    && fee.fee >= 0
                    && !fee.trade_id.is_empty()
                    && fee.trade_id == trade_id(&fee.trade_id)
                    && keys.insert((
                        &fee.venue,
                        &fee.symbol,
                        fee.side,
                        match_id(&fee.venue, day, &fee.trade_id)
                    )),
                "结算成交费用身份或金额无效"
            );
        }
        ensure!(
            self.fees.iter().map(|f| i128::from(f.fee)).sum::<i128>() == i128::from(a.commission),
            "逐笔费用与结算手续费不符"
        );
        ensure!(
            self.transfers
                .iter()
                .all(|t| t.deposit >= 0 && t.withdrawal >= 0)
                && self
                    .transfers
                    .iter()
                    .map(|t| i128::from(t.deposit) - i128::from(t.withdrawal))
                    .sum::<i128>()
                    == i128::from(a.net_cash)
                && self
                    .transfers
                    .iter()
                    .map(|t| i128::from(t.deposit) + i128::from(t.withdrawal))
                    .sum::<i128>()
                    < 1_i128 << 52,
            "出入金明细与汇总不符"
        );
        Ok(())
    }
    pub fn net_transfer(&self, kind: Kind) -> i64 {
        self.transfers
            .iter()
            .filter(|t| t.kind == kind)
            .map(|t| t.deposit - t.withdrawal)
            .sum()
    }
    pub fn income(&self) -> i64 {
        self.net_transfer(Kind::Interest) + self.net_transfer(Kind::FeeRebate)
    }
    pub fn profit(&self) -> Option<f64> {
        (!self.transfers.iter().any(|t| t.kind == Kind::Unclassified)).then(|| {
            cny(self.amounts.closing - self.amounts.opening - self.amounts.net_cash + self.income())
        })
    }
    // The statement names a trading day, not an intraday booking timestamp.
    pub fn posting_us(&self) -> Result<i64> {
        Ok(super::funds::day(&self.trading_day)
            .context("invalid settlement date")?
            .and_hms_opt(10, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_micros())
    }
}
pub async fn save(pool: &PgPool, r: &Receipt) -> Result<()> {
    let saved: Option<(String,)> = sqlx::query_as(
        "INSERT INTO cn_futures_settlements AS old (source_id,trading_day,queried_us,sha256,receipt)
         VALUES ($1,$2,$3,$4,$5) ON CONFLICT (source_id,trading_day,sha256) DO UPDATE
         SET queried_us=GREATEST(old.queried_us,excluded.queried_us),
             receipt=CASE WHEN old.queried_us < excluded.queried_us THEN excluded.receipt ELSE old.receipt END
         WHERE old.receipt-'queried_us'=excluded.receipt-'queried_us' RETURNING sha256"
    )
    .bind(&r.source_id)
    .bind(&r.trading_day)
    .bind(r.queried_us)
    .bind(&r.sha256)
    .bind(Json(r))
    .fetch_optional(pool)
    .await?;
    ensure!(
        saved.is_some(),
        "conflicting amounts for same statement digest"
    );
    Ok(())
}

/// Fetch one current revision per native day. Receipt evidence is retained independently of Exec orders.
pub async fn range(pool: &PgPool, id: &str, from: &str, to: &str) -> Result<Vec<Receipt>> {
    let rows: Vec<(Json<Receipt>,)> = sqlx::query_as(
        "SELECT DISTINCT ON (trading_day) receipt FROM cn_futures_settlements
        WHERE source_id=$1 AND trading_day BETWEEN $2 AND $3 ORDER BY trading_day,queried_us DESC",
    )
    .bind(id)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(Json(r),)| r).collect())
}
pub struct Evidence<'a> {
    days: BTreeSet<&'a str>,
    fees: BTreeMap<(&'a str, &'a str, &'a str, &'a str, Side), &'a Fee>,
}
impl<'a> Evidence<'a> {
    pub fn new(rows: &'a [Receipt]) -> Self {
        let mut days = BTreeSet::new();
        let mut fees = BTreeMap::new();
        for r in rows {
            let day = r.trading_day.as_str();
            days.insert(day);
            for f in &r.fees {
                fees.insert(
                    (
                        day,
                        f.venue.as_str(),
                        f.symbol.as_str(),
                        match_id(&f.venue, day, &f.trade_id),
                        f.side,
                    ),
                    f,
                );
            }
        }
        Self { days, fees }
    }
    pub fn apply(&self, f: &mut Fill, share: bool) -> Result<()> {
        if !self.days.contains(f.trading_day.as_str()) {
            // Exec can populate this field from a contract-rate estimate.
            if let Some(estimate) = f.commission_cny.take() {
                f.provisional_commission_cny = Some(estimate);
            }
            return Ok(());
        }
        let key = (
            f.trading_day.as_str(),
            f.venue.as_str(),
            f.symbol.as_str(),
            match_id(&f.venue, &f.trading_day, &f.trade_id),
            f.side,
        );
        let fee = self.fees.get(&key).context("已结算日缺少匹配的成交编号")?;
        Self::verify_terms(f, fee, share)?;
        f.commission_cny = Some(cny(fee.fee) * f.lots as f64 / fee.lots as f64);
        f.provisional_commission_cny = None;
        Ok(())
    }
    fn verify_terms(f: &Fill, fee: &Fee, share: bool) -> Result<()> {
        let compatible = fee.offset == f.offset
            || (fee.offset != Offset::Open
                && f.offset != Offset::Open
                && (f.offset == Offset::Close || fee.offset == Offset::Close));
        ensure!(
            (f.price - fee.price).abs() <= 2.0 * f64::EPSILON * fee.price.abs().max(1.0)
                && compatible
                && (f.lots == fee.lots || share && f.lots > 0 && f.lots < fee.lots),
            "结算单成交与执行记录不一致"
        );
        Ok(())
    }
}

/// Check the reverse direction as well, but only once Exec evidence covers the
/// entire native trading day. A mid-day snapshot can legitimately omit early fills.
pub fn verify_closed_days(
    rows: &[Receipt],
    fills: &[Fill],
    anchor_day: &str,
    through: i64,
) -> Result<()> {
    let evidence = Evidence::new(rows);
    for row in rows {
        if row.trading_day.as_str() <= anchor_day || row.posting_us()? > through {
            continue;
        }
        let mut seen = BTreeSet::new();
        for f in fills.iter().filter(|f| f.trading_day == row.trading_day) {
            let id = match_id(&f.venue, &f.trading_day, &f.trade_id);
            let key = (
                f.trading_day.as_str(),
                f.venue.as_str(),
                f.symbol.as_str(),
                id,
                f.side,
            );
            let fee = evidence.fees.get(&key).context("结算单缺少执行成交")?;
            Evidence::verify_terms(f, fee, false)?;
            ensure!(seen.insert(key), "日终出现重复的成交");
        }
        ensure!(
            seen.len() == row.fees.len(),
            "已结算日的逐笔成交尚未完整同步"
        );
    }
    Ok(())
}

pub async fn daily_summaries(pool: &PgPool, id: &str) -> Result<Vec<Receipt>> {
    let rows: Vec<(Json<Receipt>,)> = sqlx::query_as(
        "SELECT DISTINCT ON (trading_day) receipt || '{\"fees\":[]}'::jsonb FROM cn_futures_settlements
         WHERE source_id=$1 ORDER BY trading_day,queried_us DESC")
        .bind(id).fetch_all(pool).await?;
    Ok(rows.into_iter().map(|(Json(r),)| r).collect())
}
/// Subtotals over the latest archived receipt for each included trading day.
#[derive(Debug, Serialize)]
pub struct ArchivedIncome {
    pub through_day: String,
    pub interest_cny: f64,
    pub fee_rebate_cny: f64,
}

pub fn archived_income(rows: &[Receipt], day: Option<&str>) -> Option<ArchivedIncome> {
    let count = day.map_or(rows.len(), |day| {
        rows.partition_point(|r| r.trading_day.as_str() <= day)
    });
    let rows = &rows[..count];
    let through_day = rows.last()?.trading_day.clone();
    let total = |kind| {
        rows.iter()
            .map(|r| i128::from(r.net_transfer(kind)))
            .sum::<i128>() as f64
            / 100.
    };
    Some(ArchivedIncome {
        through_day,
        interest_cny: total(Kind::Interest),
        fee_rebate_cny: total(Kind::FeeRebate),
    })
}

/// Conservative about missing weekdays, like the daily funds monitor.
pub fn drawdown(rows: &[Receipt], live: Option<&super::funds::BrokerFunds>) -> Option<f64> {
    use chrono::Datelike;
    let mut series: Vec<_> = rows
        .iter()
        .rev()
        .take(super::funds::DRAWDOWN_DAYS)
        .map(|r| {
            (
                r.trading_day.as_str(),
                cny(r.amounts.opening),
                cny(r.amounts.closing),
                r.profit(),
            )
        })
        .collect();
    series.reverse();
    if let Some(f) = live {
        series.push((&f.trading_day, f.pre_balance, f.balance, Some(f.profit())));
    }
    let window = series.get(series.len().checked_sub(super::funds::DRAWDOWN_DAYS)?..)?;
    let (mut index, mut peak, mut worst) = (1.0_f64, 1.0_f64, 0.0_f64);
    for (i, &(d, base, _, profit)) in window.iter().enumerate() {
        if base <= 0. {
            return None;
        }
        if i > 0 {
            let (prior, _, close, _) = window[i - 1];
            let mut next = super::funds::day(prior)?.succ_opt()?;
            while next.weekday().number_from_monday() > 5 {
                next = next.succ_opt()?;
            }
            if super::funds::day(d)? != next || (base - close).abs() > 0.005 {
                return None;
            }
        }
        index *= 1. + profit? / base;
        peak = peak.max(index);
        worst = worst.max((peak - index) / peak);
    }
    Some(worst * 100.)
}

#[cfg(test)]
mod tests;

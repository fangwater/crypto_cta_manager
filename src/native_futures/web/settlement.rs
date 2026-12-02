use super::*;
use crate::native_futures::settlement::{self, Receipt};
use axum::extract::DefaultBodyLimit;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::collections::BTreeSet;

fn mac(token: &str) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes()).expect("HMAC accepts any key");
    mac.update(b"cn-futures/settlement-upload");
    mac
}
pub(super) fn credentials(cfg: &Config) -> Result<BTreeMap<String, [u8; 32]>> {
    let mut used = BTreeSet::new();
    for name in cfg
        .exec_plan_readers
        .values()
        .chain(
            cfg.sources
                .iter()
                .filter_map(|s| s.sync.as_ref().map(|s| &s.token_env)),
        )
        .chain(cfg.sync_export.iter().map(|s| &s.token_env))
        .chain(std::iter::once(&cfg.database.url_env))
    {
        if let Ok(v) = std::env::var(name) {
            used.insert(mac(&v).finalize().into_bytes().to_vec());
        }
    }
    let writers: BTreeMap<String, String> = match std::env::var("CN_FUTURES_SETTLEMENT_WRITERS") {
        Ok(v) => {
            serde_json::from_str(&v).context("invalid settlement writer environment mapping")?
        }
        Err(std::env::VarError::NotPresent) => return Ok(BTreeMap::new()),
        Err(e) => return Err(e.into()),
    };
    writers
        .iter()
        .map(|(id, name)| {
            ensure!(
                cfg.sources
                    .iter()
                    .any(|s| s.enabled && s.adapter == "ctp" && s.id == *id),
                "unknown settlement source"
            );
            let value = std::env::var(name).context("missing settlement upload credential")?;
            ensure!(
                (32..=256).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic()),
                "invalid settlement credential"
            );
            let digest: [u8; 32] = mac(&value).finalize().into_bytes().into();
            ensure!(
                used.insert(digest.to_vec()),
                "settlement writer requires dedicated source credentials"
            );
            Ok((id.clone(), digest))
        })
        .collect()
}
pub(super) fn routes(service: Service) -> Router {
    Router::new()
        .route("/api/native/settlements/{id}", get(manifest))
        .route("/api/native/settlements/{id}/{day}", put(accept))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
        .with_state(service)
}
fn authorize(s: &Service, id: &str, headers: &HeaderMap) -> Result<(), ApiError> {
    let key = s
        .config
        .settlement_writers_hash
        .get(id)
        .ok_or_else(forbidden)?;
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .ok_or_else(forbidden)?;
    mac(token).verify_slice(key).map_err(|_| forbidden())?;
    Ok(())
}
async fn manifest(
    State(s): State<Service>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    authorize(&s, &id, &headers)?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT ON (trading_day) trading_day,sha256
       FROM cn_futures_settlements WHERE source_id=$1 ORDER BY trading_day,queried_us DESC",
    )
    .bind(&id)
    .fetch_all(&s.pool)
    .await
    .context("read settlement manifest")?;
    body(rows.into_iter().collect::<BTreeMap<_, _>>())
}
async fn accept(
    State(s): State<Service>,
    Path((id, day)): Path<(String, String)>,
    headers: HeaderMap,
    Json(r): Json<Receipt>,
) -> ApiResult {
    authorize(&s, &id, &headers)?;
    r.validate(&id, &day).map_err(bad)?;
    settlement::save(&s.pool, &r).await?;
    body(json!({"sha256":r.sha256,"trading_day":day}))
}
pub(super) async fn receipt(
    State(s): State<Service>,
    Extension(access): Extension<Arc<SourceAccess>>,
    Path((id, day)): Path<(String, String)>,
) -> ApiResult {
    if !access.view.contains(&id) {
        return Err(forbidden());
    }
    super::super::reference::valid_day(&day).map_err(bad)?;
    let mut rows = settlement::range(&s.pool, &id, &day, &day).await?;
    body(
        rows.pop()
            .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "该交易日尚无已归档结算单".into()))?,
    )
}
pub(super) async fn reconcile_fees<'a>(
    s: &Service,
    id: &str,
    start: i64,
    end: i64,
    shares: bool,
    fills: impl Iterator<Item = &'a mut nav::Fill>,
) -> Result<Vec<Receipt>> {
    if !s.config.settlement_writers_hash.contains_key(id) {
        return Ok(vec![]);
    }
    let date = |us| -> Result<String> {
        Ok(chrono::DateTime::from_timestamp_micros(us)
            .context("settlement window out of range")?
            .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
            .format("%Y%m%d")
            .to_string())
    };
    let mut lo = date(start)?;
    let mut hi = date(end)?;
    let selected: Vec<_> = fills
        .filter(|f| (start..=end).contains(&f.received_us))
        .collect();
    for fill in &selected {
        if fill.trading_day < lo {
            lo.clone_from(&fill.trading_day);
        }
        if fill.trading_day > hi {
            hi.clone_from(&fill.trading_day);
        }
    }
    let rows = settlement::range(&s.pool, id, &lo, &hi).await?;
    let evidence = settlement::Evidence::new(&rows);
    for f in selected {
        evidence.apply(f, shares)?;
    }
    Ok(rows)
}

pub(super) async fn cost_fees<'a>(
    s: &Service,
    id: &str,
    trades: impl Iterator<Item = &'a mut crate::native_futures::records::Trade>,
) -> Result<(), ApiError> {
    if !s.config.settlement_writers_hash.contains_key(id) {
        return Ok(());
    }
    let trades: Vec<_> = trades.collect();
    let dates = || trades.iter().map(|trade| trade.trading_day.as_str());
    let Some((from, to)) = dates().min().zip(dates().max()) else {
        return Ok(());
    };
    let rows = settlement::range(&s.pool, id, from, to).await?;
    let evidence = settlement::Evidence::new(&rows);
    for trade in trades {
        let mut fill = nav::source::fill(id, trade.clone());
        evidence
            .apply(&mut fill, false)
            .map_err(|error| ApiError(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()))?;
        trade.commission_cny = fill.commission_cny;
    }
    Ok(())
}

pub(super) fn account_income(
    report: &mut nav::Report,
    rows: &[Receipt],
    include_in_nav: bool,
) -> Result<()> {
    use chrono::{DateTime, Datelike, Days, FixedOffset};
    use settlement::{IncomeDay, IncomeSummary, Kind, cny};
    if !report.ready {
        return Ok(());
    }
    let mut days = Vec::new();
    let mut unclassified_days = Vec::new();
    let (mut interest, mut rebates) = (0_i64, 0_i64);
    for row in rows {
        let at = row.posting_us()?;
        if at > report.start_us && at <= report.end_us {
            if row.profit().is_none() {
                ensure!(!include_in_nav, "结算单存在未分类的出入金，账户收益待核实");
                unclassified_days.push(row.trading_day.clone());
            }
            let interest_fen = row.net_transfer(Kind::Interest);
            let rebate_fen = row.net_transfer(Kind::FeeRebate);
            interest += interest_fen;
            rebates += rebate_fen;
            days.push(IncomeDay {
                trading_day: row.trading_day.clone(),
                posting_us: at,
                interest_cny: cny(interest_fen),
                fee_rebate_cny: cny(rebate_fen),
            });
        }
    }
    if include_in_nav {
        for p in report.points.iter_mut().chain(report.summary.iter_mut()) {
            let adjustment = days
                .iter()
                .filter(|day| day.posting_us <= p.timestamp_us)
                .map(|day| day.interest_cny + day.fee_rebate_cny)
                .sum::<f64>();
            p.settlement_income_cny = adjustment;
            p.nav_before_fees_cny += adjustment;
            if let Some(after) = &mut p.nav_after_fees_cny {
                *after += adjustment;
            }
        }
    }
    let shanghai = FixedOffset::east_opt(8 * 3600).unwrap();
    let local = |us| -> Result<_> {
        Ok(DateTime::from_timestamp_micros(us)
            .context("invalid NAV window")?
            .with_timezone(&shanghai))
    };
    let mut date = local(report.start_us)?.date_naive();
    let end = local(report.end_us)?.date_naive();
    let mut missing_weekdays = Vec::new();
    while date <= end {
        let at = date
            .and_hms_opt(18, 0, 0)
            .unwrap()
            .and_local_timezone(shanghai)
            .unwrap()
            .timestamp_micros();
        if date.weekday().number_from_monday() <= 5
            && report.start_us < at
            && at <= report.end_us
            && !days.iter().any(|day| day.posting_us == at)
        {
            missing_weekdays.push(date.to_string());
        }
        date = date
            .checked_add_days(Days::new(1))
            .context("invalid NAV date")?;
    }
    report.settlement = Some(IncomeSummary {
        interest_cny: (!days.is_empty()).then(|| cny(interest)),
        fee_rebate_cny: (!days.is_empty()).then(|| cny(rebates)),
        days,
        missing_weekdays,
        unclassified_days,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_futures::settlement::{Amounts, Kind, Transfer};

    #[test]
    fn daily_income_enters_once_across_adjacent_windows() {
        let receipt = Receipt {
            source_id: "account".into(),
            trading_day: "20261120".into(),
            currency: "CNY".into(),
            sha256: "b".repeat(64),
            queried_us: 1_796_000_000_000_000,
            amounts: Amounts {
                opening: 0,
                closing: 15000,
                equity: 15000,
                net_cash: 15000,
                close_pnl: 0,
                position_pnl: 0,
                commission: 0,
                margin: 0,
                available: 15000,
            },
            transfers: vec![
                Transfer {
                    kind: Kind::FeeRebate,
                    deposit: 5000,
                    withdrawal: 0,
                },
                Transfer {
                    kind: Kind::Capital,
                    deposit: 10000,
                    withdrawal: 0,
                },
            ],
            fees: vec![],
        };
        let at = receipt.posting_us().unwrap();
        let point = |timestamp_us| nav::Point {
            timestamp_us,
            settlement_income_cny: 0.,
            nav_before_fees_cny: 2.,
            realized_cny: 2.,
            floating_cny: 0.,
            fees_cny: Some(1.),
            nav_after_fees_cny: Some(1.),
            gross_position_cny: 0.,
            net_position_cny: 0.,
        };
        for (start, end, adjustment) in [(at - 1, at, 50.), (at, at + 1, 0.)] {
            let mut report =
                nav::Report::unavailable("account", start, start, end, end, String::new());
            report.ready = true;
            report.points = vec![point(start), point(end)];
            report.summary = Some(point(end));
            account_income(&mut report, std::slice::from_ref(&receipt), true).unwrap();
            let settlement = report.settlement.as_ref().unwrap();
            assert_eq!(settlement.fee_rebate_cny, (start < at).then_some(50.));
            assert_eq!(settlement.interest_cny, (start < at).then_some(0.));
            assert_eq!(report.points[0].settlement_income_cny, 0.);
            for p in [&report.points[1], report.summary.as_ref().unwrap()] {
                assert_eq!(p.settlement_income_cny, adjustment);
                assert_eq!(p.nav_after_fees_cny, Some(1. + adjustment));
                assert_eq!(p.realized_cny, 2.);
                assert_eq!(p.fees_cny, Some(1.));
            }
            let mut strategy =
                nav::Report::unavailable("account", start, start, end, end, String::new());
            strategy.ready = true;
            strategy.summary = Some(point(end));
            account_income(&mut strategy, std::slice::from_ref(&receipt), false).unwrap();
            assert_eq!(
                strategy.settlement.unwrap().fee_rebate_cny,
                settlement.fee_rebate_cny
            );
            assert_eq!(strategy.summary.unwrap().nav_after_fees_cny, Some(1.));
        }
    }
}

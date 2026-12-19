//! Daily equity reconstruction and read-only access to the saved results.
use super::*;
use crate::account_overview::{daily, date_label, day_start, selected_day};

const DAY_MS: i64 = 86_400_000;

#[derive(Deserialize)]
pub(super) struct DailyEquityQuery {
    start_date: Option<String>,
    end_date: Option<String>,
}

impl DailyEquityQuery {
    fn bounds(&self, today: i64) -> Result<(i64, i64)> {
        let start = self.start_date.as_deref().map(selected_day).transpose()?;
        let end = self.end_date.as_deref().map(selected_day).transpose()?;
        let start = start.unwrap_or(i64::MIN);
        let end = end.unwrap_or(today);
        anyhow::ensure!(start <= today && end <= today, "future date is unavailable");
        anyhow::ensure!(start <= end, "start_date must not be after end_date");
        Ok((start, end))
    }
}

#[derive(Serialize)]
struct DailyEquityReport {
    source_id: String,
    timezone: &'static str,
    quote_currency: &'static str,
    rows: Vec<DailyEquityPoint>,
}

#[derive(Serialize)]
struct DailyEquityPoint {
    date: String,
    boundary_ts_ms: i64,
    equity: f64,
    previous_equity: Option<f64>,
    drawdown_15d_percent: Option<f64>,
    computed_at_ms: i64,
}

pub(super) async fn report(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
    Query(query): Query<DailyEquityQuery>,
    Extension(visible): Extension<VisibleSources>,
) -> Result<Response, ApiError> {
    if !visible.0.contains(&source_id) {
        return Ok(forbidden("you are not authorized to view this account"));
    }
    if !state
        .config
        .sources
        .iter()
        .any(|source| source.enabled && source.id == source_id && supports_daily_equity(source))
    {
        return Ok(not_found("daily equity is unavailable for this account"));
    }
    let (start, end) = match query.bounds(day_start(unix_now_ms())) {
        Ok(bounds) => bounds,
        Err(error) => return Ok(bad_request(error.to_string())),
    };
    let rows = daily::load_range(&state.pool, &source_id, start, end)
        .await?
        .into_iter()
        .map(|row| DailyEquityPoint {
            date: date_label(row.boundary_ts_ms),
            boundary_ts_ms: row.boundary_ts_ms,
            equity: row.equity,
            previous_equity: row.previous_equity,
            drawdown_15d_percent: row.drawdown_15d_percent,
            computed_at_ms: row.anchor.computed_at_ms,
        })
        .collect();
    Ok((
        NO_STORE,
        Json(DailyEquityReport {
            source_id,
            timezone: "Asia/Shanghai",
            quote_currency: "USDT",
            rows,
        }),
    )
        .into_response())
}

fn supports_daily_equity(source: &SourceConfig) -> bool {
    matches!(source.venue.as_str(), "binance-futures" | "okex-futures")
}

pub(super) fn spawn(state: WebState) {
    tokio::spawn(async move {
        let mut loaded = BTreeSet::new();
        let mut retry_after = BTreeMap::new();
        // A host operator may reprice exactly one saved daily generation
        // after the execution owner has corrected its historical fills.
        let repair = std::env::var("CTA_EQUITY_REPAIR_ANCHOR").ok();
        let mut repair_pending = BTreeMap::new();
        let mut timer = tokio::time::interval(Duration::from_secs(30));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            // Paper accounts have no exchange equity to reconstruct.
            let day = day_start(unix_now_ms());
            let mut sources = state
                .config
                .sources
                .iter()
                .filter(|source| source.enabled && !source.is_paper())
                .collect::<Vec<_>>();
            sources.sort_by_cached_key(|source| {
                !state.account_overview.missing_opening(&source.id, day)
            });
            for source in sources {
                if retry_after
                    .get(&source.id)
                    .is_some_and(|at| Instant::now() < *at)
                {
                    continue;
                }
                let result = async {
                    if !loaded.contains(&source.id) {
                        let rows = daily::load(&state.pool, &source.id).await?;
                        if let Some(expected) = repair_generation(repair.as_deref(), &source.id, &rows) {
                            repair_pending.insert(source.id.clone(), expected);
                        }
                        state.account_overview.set_daily(&source.id, rows)?;
                        loaded.insert(source.id.clone());
                    }
                    let day = day_start(unix_now_ms());
                    let expected = repair_pending.get(&source.id).copied();
                    if expected.is_none() && state.account_overview.rebuilt_day(&source.id).is_some_and(|last| last >= day) { return Ok(()); }
                    let rows = rebuild(&state, source).await?;
                    let saved = daily::save(&state.pool, &rows, expected).await?;
                    let rows = if saved { rows } else { daily::load(&state.pool, &source.id).await? };
                    let count = rows.len();
                    state.account_overview.set_daily(&source.id, rows)?;
                    repair_pending.remove(&source.id);
                    info!(source_id = %source.id, daily_points = count, ?expected, saved, "account equity daily reconstruction ready");
                    anyhow::Ok(())
                }.await;
                if let Err(error) = result {
                    warn!(source_id = %source.id, %error, "daily account equity reconstruction deferred; retaining prior result");
                    retry_after.insert(source.id.clone(), Instant::now() + Duration::from_secs(60));
                } else {
                    retry_after.remove(&source.id);
                }
            }
        }
    });
}

fn repair_generation(
    request: Option<&str>,
    source: &str,
    rows: &[daily::DailyEquity],
) -> Option<i64> {
    let latest = rows.iter().max_by_key(|r| r.anchor.day_ms)?;
    let computed = latest.anchor.computed_at_ms;
    (computed > 0 && latest.source_id == source && request? == format!("{source}@{computed}"))
        .then_some(computed)
}

async fn rebuild(state: &WebState, source: &SourceConfig) -> Result<Vec<daily::DailyEquity>> {
    anyhow::ensure!(
        supports_daily_equity(source),
        "account NAV and equity currency must be compatible"
    );
    let strategy_allocation = !state.funding.settings(&source.id).enabled;
    let (through_ms, timelines, symbols) = {
        let cache = state.cache.read().await;
        let cache = cache.report()?;
        // Preflight from the existing strategy ledger, without replaying all
        // historical fills or loading minute bars just to discover a cold rate.
        let symbols = if strategy_allocation {
            let report = cache
                .dashboard
                .report
                .sources
                .iter()
                .find(|row| row.source_id == source.id)
                .context("missing daily NAV source")?;
            let mut symbols = BTreeSet::new();
            for market in &report.symbols {
                for v in &market.venues {
                    if matches!(v.venue_code, 1 | 3)
                        && crate::funding_rates::supported_symbol(&market.symbol)
                    {
                        symbols.insert(crate::market_data::cache_symbol(
                            &market.symbol,
                            v.venue_code,
                        )?);
                    }
                }
            }
            symbols.into_iter().collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        (cache.scan_started_ms, cache.nav_timelines.clone(), symbols)
    };
    let max_age = state
        .refresh_interval_secs
        .saturating_mul(2)
        .saturating_mul(1000)
        .saturating_add(45_000)
        .min(i64::MAX as u64) as i64;
    let day = day_start(unix_now_ms());
    // Match the NAV page default: actual funding uses account mode; otherwise
    // include the existing strategy allocation snapshot in the account total.
    // Starting from zero when only a strategy snapshot exists can invert PnL.
    let earliest = timelines
        .start_ts_us(&source.id, through_ms * 1000, strategy_allocation)
        .context("account NAV history unavailable")?;
    // The public funding cache and overview cover the most recent month. Existing
    // daily database records outside this moving rebuild window are retained.
    let first_boundary_ms = first_settlement_boundary_ms(earliest);
    let start = first_boundary_ms.max(day - 29 * DAY_MS);
    anyhow::ensure!(
        start <= day,
        "account has not crossed its first Shanghai settlement boundary"
    );
    let mut cutoff = through_ms;
    if !symbols.is_empty() {
        let priority = state.account_overview.missing_opening(&source.id, day);
        cutoff = state
            .funding_rates
            .equity_cutoff(
                &symbols,
                start * 1000,
                day * 1000,
                through_ms * 1000,
                priority,
            )
            .with_context(|| {
                format!(
                    "waiting for estimated funding coverage across {} markets",
                    symbols.len()
                )
            })?
            / 1000;
    }
    // Still require a connected equity feed and a current NAV generation.
    // Use only a factual, fresh-at-capture sample from this Shanghai day, at
    // or before the last timestamp all funding markets can price together.
    let live = state
        .account_overview
        .reconstruction_anchor(&source.id, through_ms, max_age)
        .context("waiting for matching fresh equity and NAV generation")?;
    let observation = if live.equity_at_ms <= cutoff {
        live
    } else {
        state
            .account_overview
            .reconstruction_anchor(&source.id, cutoff, DAY_MS)
            .context("waiting for equity within funding coverage")?
    };
    anyhow::ensure!(
        observation.equity_at_ms >= day,
        "waiting for equity after Shanghai midnight"
    );
    let snapshot = rebuild_timeline_snapshot(
        state.clone(),
        TimelineQuery {
            start_ms: Some(start),
            end_ms: Some(observation.equity_at_ms),
            source_ids: Some(source.id.clone()),
            max_points: Some(10_000),
            include_theoretical: Some(false),
            ..Default::default()
        },
        strategy_allocation,
        BTreeSet::from([source.id.clone()]),
    )
    .await
    .map_err(|error| error.0)?
    .map_err(|_| anyhow::anyhow!("account NAV range is not ready"))?;
    // The interactive endpoint can use trade-price estimates beyond retention;
    // persisted daily audit anchors must still require complete minute marks.
    anyhow::ensure!(
        snapshot.report.valuation == "quantity_fifo_closed_1m_window_delta",
        "daily equity reconstruction requires complete minute-close valuation"
    );
    anyhow::ensure!(
        strategy_allocation == !state.funding.settings(&source.id).enabled,
        "funding selection changed during reconstruction"
    );
    let (funding_mode, values) = if snapshot.funding.summary.enabled {
        anyhow::ensure!(
            snapshot.funding.summary.status == "ok",
            "actual funding history is not ready"
        );
        (
            "actual",
            snapshot
                .funding
                .points
                .iter()
                .map(|point| (point.ts_us / 1000, point.total_nav_after_fee_quote))
                .collect::<Vec<_>>(),
        )
    } else {
        let estimate = &snapshot.estimated_funding;
        anyhow::ensure!(
            !estimate.loading
                && estimate.income_quote.is_some()
                && estimate.unavailable_reason.is_none(),
            "estimated funding history is not ready"
        );
        let hour_start_us = observation.equity_at_ms.div_euclid(3_600_000) * 3_600_000_000;
        anyhow::ensure!(
            estimate
                .synced_through_ts_us
                .is_none_or(|ts| ts >= hour_start_us),
            "waiting for current funding settlement coverage"
        );
        (
            "estimated",
            estimate
                .points
                .iter()
                .map(|point| (point.ts_us / 1000, point.total_nav_after_fee_quote))
                .collect::<Vec<_>>(),
        )
    };
    daily::reconstruct(
        &source.id,
        daily::EquityAnchor {
            day_ms: day,
            ts_ms: observation.equity_at_ms,
            equity: observation.equity,
            nav_change_quote: 0.0,
            coverage_start_ms: start,
            nav_generated_at_us: snapshot.generated_at_us,
            funding_mode: funding_mode.into(),
            strategy_allocation,
            valuation: snapshot.report.valuation.into(),
            computed_at_ms: unix_now_ms(),
            drawdown_15d_percent: None,
        },
        &values,
    )
}

/// Never extend the available NAV backwards across an incomplete first local day.
fn first_settlement_boundary_ms(earliest_us: i64) -> i64 {
    let opening = day_start(earliest_us.div_euclid(1000));
    if opening * 1000 < earliest_us {
        opening + DAY_MS
    } else {
        opening
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daily_range_uses_inclusive_shanghai_boundaries() {
        let today = selected_day("2026-12-11").unwrap();
        let mut query = DailyEquityQuery {
            start_date: None,
            end_date: None,
        };
        assert_eq!(query.bounds(today).unwrap(), (i64::MIN, today));

        query.start_date = Some("2026-12-10".into());
        assert_eq!(query.bounds(today).unwrap(), (today - DAY_MS, today));
        query.end_date = query.start_date.clone();
        assert_eq!(
            query.bounds(today).unwrap(),
            (today - DAY_MS, today - DAY_MS)
        );

        for end in ["2026-12-09", "2026-12-12", "2026-12-1", "2026-02-30"] {
            query.end_date = Some(end.into());
            assert!(query.bounds(today).is_err(), "accepted {end}");
        }
    }

    #[test]
    fn shanghai_first_boundary_respects_microsecond_history_start() {
        let midnight = crate::account_overview::selected_day("2026-10-19").unwrap();
        assert_eq!(first_settlement_boundary_ms(midnight * 1000 - 1), midnight);
        assert_eq!(first_settlement_boundary_ms(midnight * 1000), midnight);
        assert_eq!(
            first_settlement_boundary_ms(midnight * 1000 + 1),
            midnight + DAY_MS
        );
        // UTC midnight is already 08:00 Shanghai: the next complete boundary is tomorrow.
        assert_eq!(
            first_settlement_boundary_ms((midnight + 8 * 3_600_000) * 1000),
            midnight + DAY_MS
        );
    }
}

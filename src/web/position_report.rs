//! Per-account switch, download and daily job of the 08:00 position report.
use super::*;
use crate::account_overview::selected_day;
use crate::position_report::{self as report, Position};

/// Late exchange reports of fills before 08:00 have been stored by then.
const SETTLE_MS: i64 = 60_000;
const MINUTE_US: i64 = 60_000_000;

fn supported<'a>(state: &'a WebState, source_id: &str) -> Option<&'a SourceConfig> {
    state.config.sources.iter().find(|source| {
        source.id == source_id
            && source.enabled
            && matches!(source.venue.as_str(), "binance-futures" | "okex-futures")
    })
}

#[derive(Serialize)]
struct Answer {
    supported: bool,
    #[serde(flatten)]
    settings: report::Settings,
}

async fn answer(state: &WebState, source_id: &str) -> Result<Response, ApiError> {
    let supported = state.klines.enabled() && supported(state, source_id).is_some();
    let settings = if supported {
        report::settings(&state.pool, source_id).await?
    } else {
        Default::default()
    };
    Ok((
        NO_STORE,
        Json(Answer {
            supported,
            settings,
        }),
    )
        .into_response())
}

/// View and configure permission are checked by the account middleware.
pub(super) async fn settings(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
) -> Result<Response, ApiError> {
    answer(&state, &source_id).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Save {
    enabled: bool,
}

pub(super) async fn save(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(source_id): Path<String>,
    Json(request): Json<Save>,
) -> Result<Response, ApiError> {
    if !state.klines.enabled() || supported(&state, &source_id).is_none() {
        return Ok(not_found("该账户不支持持仓报表"));
    }
    report::set_enabled(
        &state.pool,
        &source_id,
        request.enabled,
        user.user_id,
        unix_now_ms(),
    )
    .await?;
    info!(
        source_id,
        user_id = user.user_id,
        enabled = request.enabled,
        "position report setting updated"
    );
    answer(&state, &source_id).await
}

#[derive(Deserialize)]
pub(super) struct Range {
    start_date: Option<String>,
    end_date: Option<String>,
}

pub(super) async fn export(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
    Query(range): Query<Range>,
) -> Result<Response, ApiError> {
    if supported(&state, &source_id).is_none() {
        return Ok(not_found("该账户不支持持仓报表"));
    }
    let dates = [&range.start_date, &range.end_date];
    for date in dates.into_iter().flatten() {
        if let Err(error) = selected_day(date) {
            return Ok(bad_request(error.to_string()));
        }
    }
    let [start, end] = dates.map(|date| date.as_deref());
    let rows = report::rows(&state.pool, &source_id, start, end).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"positions_{source_id}.csv\""),
            ),
            (header::CACHE_CONTROL, "no-store".to_owned()),
        ],
        report::csv(&rows),
    )
        .into_response())
}

/// Holdings at `report_ms`, each with the close of the minute ending there.
async fn holdings(state: &WebState, source_id: &str, report_ms: i64) -> Result<Vec<Position>> {
    let report_us = report_ms * 1000;
    let ledger = {
        let cache = state.cache.read().await;
        let cache = cache.report()?;
        anyhow::ensure!(
            cache.scan_started_ms >= report_ms + SETTLE_MS,
            "waiting for the account's fills up to 08:00"
        );
        cache.nav_timelines.clone()
    };
    let id = source_id.to_owned();
    let held = tokio::task::spawn_blocking(move || {
        crate::analysis::run(|| ledger.positions_at(&id, report_us))
    })
    .await??;
    let mut positions = Vec::with_capacity(held.len());
    for ((symbol, venue), quantity) in held {
        let key = crate::market_data::cache_symbol(&symbol, venue)?;
        let open = report_us - MINUTE_US;
        state.klines.ensure_range(&key, open, report_us).await?;
        let candle = state
            .klines
            .get(&key, open)?
            .with_context(|| format!("no one-minute price for {symbol} at 08:00"))?;
        positions.push(Position {
            symbol,
            quantity,
            price: candle.close,
        });
    }
    Ok(positions)
}

pub(super) fn spawn(state: WebState) {
    if !state.klines.enabled() {
        return;
    }
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(30));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut errors = BTreeMap::new();
        loop {
            timer.tick().await;
            let due = match report::due(&state.pool, unix_now_ms() - SETTLE_MS).await {
                Ok(due) => due,
                Err(error) => {
                    warn!(%error, "position report settings unavailable");
                    continue;
                }
            };
            for (source_id, report_ms) in due {
                let Some(source) = supported(&state, &source_id) else {
                    continue;
                };
                let result = async {
                    let positions = holdings(&state, &source_id, report_ms).await?;
                    let account = postgres::load_source_aliases(&state.pool)
                        .await?
                        .remove(&source_id)
                        .unwrap_or_else(|| source.display_name().to_string());
                    let count = positions.len();
                    if report::save(&state.pool, &source_id, &account, report_ms, &positions)
                        .await?
                    {
                        info!(source_id, report_ms, count, "position report stored");
                    }
                    anyhow::Ok(())
                }
                .await;
                let error = result.err().map(|error| format!("{error:#}"));
                // Retried every round; report and store only what changed.
                if errors.get(&source_id) != error.as_ref()
                    && let Some(error) = &error
                {
                    warn!(source_id, report_ms, error, "position report deferred");
                    if let Err(error) = report::record_error(&state.pool, &source_id, error).await {
                        warn!(source_id, %error, "position report error not stored");
                    }
                }
                match error {
                    Some(error) => errors.insert(source_id, error),
                    None => errors.remove(&source_id),
                };
            }
        }
    });
}

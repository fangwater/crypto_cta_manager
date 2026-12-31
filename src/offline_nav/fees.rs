//! Fees by the rates of their time. For exported trades that is what Binance
//! charged. Synced fills have no charged fee, so an account whose rates changed
//! may have a schedule, applied instead of its single configured rate.
use super::*;
use crate::nav::{NavTimelineCache, NavTimelineReport, NavTotals, UNALLOCATED_STRATEGY};

const FILE: &str = "fees.bin";

/// Running total after each trade, in time order.
#[derive(Debug, Default)]
struct Running(Vec<(i64, f64)>);

impl Running {
    fn new(rows: impl IntoIterator<Item = (i64, f64)>) -> Self {
        let mut total = 0.0;
        Self(
            rows.into_iter()
                .map(|(ts, fee)| {
                    total += fee;
                    (ts, total)
                })
                .collect(),
        )
    }

    /// Fees of trades in `[from, to]`.
    fn between(&self, from: i64, to: i64) -> f64 {
        let before = |end: usize| end.checked_sub(1).map_or(0.0, |last| self.0[last].1);
        before(self.0.partition_point(|row| row.0 <= to))
            - before(self.0.partition_point(|row| row.0 < from))
    }
}

#[derive(Debug)]
pub struct Fees {
    total: Running,
    symbols: BTreeMap<String, Running>,
    /// Present when these are corrections to add to the configured-rate estimate.
    strategies: Option<BTreeMap<String, Running>>,
}

/// Rates from `from_ms` on, as fractions. Quotes with their own configured rates
/// are not affected.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Period {
    from_ms: i64,
    maker: f64,
    taker: f64,
    /// Contracts whose maker rate differs.
    #[serde(default)]
    maker_by_symbol: BTreeMap<String, f64>,
}

pub(super) fn schedule_path(data: &Path, source_id: &str) -> Result<PathBuf> {
    Ok(data
        .join("fee_rates")
        .join(format!("{}.json", safe_id(source_id)?)))
}

/// Corrections for a synced account, or nothing when it has no schedule.
pub(super) fn scheduled(
    data: &Path,
    meta: &Meta,
    cache: &NavTimelineCache,
) -> Result<Option<Fees>> {
    let path = schedule_path(data, &meta.source_id)?;
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let periods: Vec<Period> =
        serde_json::from_slice(&bytes).with_context(|| format!("invalid {}", path.display()))?;
    ensure!(
        !periods.is_empty()
            && periods.is_sorted_by(|a, b| a.from_ms < b.from_ms)
            && periods.iter().all(|p| {
                let special = p.maker_by_symbol.values();
                // A rate above one percent is a wrong unit.
                [&p.maker, &p.taker]
                    .into_iter()
                    .chain(special)
                    .all(|rate| rate.abs() < 0.01)
            }),
        "invalid rates or order in {}",
        path.display()
    );
    let mut total = Vec::new();
    let mut symbols = BTreeMap::<String, Vec<(i64, f64)>>::new();
    let mut strategies = BTreeMap::<String, Vec<(i64, f64)>>::new();
    cache.visit_charged_fills(&meta.source_id, |fill| {
        let next = periods.partition_point(|p| p.from_ms * 1000 <= fill.ts_us);
        let own_rate = meta
            .quote_fee_rates
            .contains_key(crate::config::symbol_quote(fill.symbol));
        let Some(period) = next.checked_sub(1).map(|at| &periods[at]) else {
            return;
        };
        if own_rate {
            return;
        }
        let change = if fill.maker {
            let special = period.maker_by_symbol.get(fill.symbol);
            special.unwrap_or(&period.maker) - meta.maker_fee_rate
        } else {
            period.taker - meta.taker_fee_rate
        };
        if change == 0.0 {
            return;
        }
        let row = |notional: f64| (fill.ts_us, notional * change);
        total.push(row(fill.notional));
        let own = symbols.entry(fill.symbol.to_owned()).or_default();
        own.push(row(fill.notional));
        let mut rest = fill.notional;
        for (name, notional) in fill.owners {
            rest -= notional;
            strategies.entry(name).or_default().push(row(notional));
        }
        // The account minus its named strategies, as in the curves themselves.
        if rest.abs() > 1e-9 * fill.notional {
            let own = strategies.entry(UNALLOCATED_STRATEGY.into()).or_default();
            own.push(row(rest));
        }
    })?;
    let running = |rows: BTreeMap<String, Vec<_>>| {
        rows.into_iter()
            .map(|(name, rows)| (name, Running::new(rows)))
            .collect()
    };
    Ok(Some(Fees {
        total: Running::new(total),
        symbols: running(symbols),
        strategies: Some(running(strategies)),
    }))
}

/// Per symbol `(time, fee)` in time order, beside the trades themselves.
pub(super) fn write(dir: &Path, rows: &BTreeMap<String, Vec<(i64, f64)>>) -> Result<()> {
    let mut file = fs::File::create(dir.join(FILE))?;
    file.write_all(&rmp_serde::to_vec(rows)?)?;
    file.sync_all()?;
    Ok(())
}

pub(super) fn read(dir: &Path) -> Result<Fees> {
    let path = dir.join(FILE);
    let bytes = fs::read(&path)
        .with_context(|| format!("{}: import this history again", path.display()))?;
    let rows: BTreeMap<String, Vec<(i64, f64)>> = rmp_serde::from_slice(&bytes)?;
    let mut all: Vec<_> = rows.values().flatten().copied().collect();
    all.sort_by_key(|row| row.0);
    Ok(Fees {
        total: Running::new(all),
        symbols: rows
            .into_iter()
            .map(|(symbol, rows)| (symbol, Running::new(rows)))
            .collect(),
        strategies: None,
    })
}

fn charge(totals: &mut NavTotals, fee: f64) {
    totals.estimated_trading_fee_quote = fee;
    totals.realized_pnl_after_fee_quote = totals.realized_pnl_before_fee_quote - fee;
    totals.nav_change_after_fee_quote = totals.nav_change_before_fee_quote - fee;
}

impl Fees {
    /// Charge every series. Exported trades have no strategy, so their strategy
    /// series are left alone; the caller shows the account instead.
    pub(super) fn apply(&self, report: &mut NavTimelineReport) {
        let (start, end) = (report.start_ts_us, report.end_ts_us);
        let none = Running::default();
        let set = |totals: &mut NavTotals, fees: &Running, to: i64| {
            let held = match self.strategies {
                Some(_) => totals.estimated_trading_fee_quote,
                None => 0.0,
            };
            charge(totals, held + fees.between(start, to));
        };
        let series = |points: &mut [crate::nav::NavTimelinePoint], fees: &Running| {
            // The first point is the zero line, even for a trade in that instant.
            for point in points {
                if point.ts_us > start || start == end {
                    set(&mut point.totals, fees, point.ts_us);
                }
            }
        };
        let own = |symbol: &str| self.symbols.get(symbol).unwrap_or(&none);
        set(&mut report.summary, &self.total, end);
        series(&mut report.points, &self.total);
        for row in &mut report.symbols {
            set(&mut row.totals, own(&row.symbol), end);
        }
        for row in &mut report.symbol_points {
            series(&mut row.points, own(&row.symbol));
        }
        for row in &mut report.strategy_points {
            let Some(strategies) = &self.strategies else {
                break;
            };
            let fees = strategies.get(&row.strategy).unwrap_or(&none);
            set(&mut row.summary, fees, end);
            series(&mut row.points, fees);
        }
    }
}

//! One long minute-priced window replayed as consecutive pieces in parallel.
//! Each piece resumes from the cached FIFO checkpoint before it, so NAV changes
//! add up to the sequential replay: a piece ends exactly on a tick, and the next
//! starts one microsecond later, valued at the same completed minute.
use super::*;
use anyhow::ensure;

const MAX_SEGMENTS: i64 = 128;
/// Below the per-symbol sampling limit, so pieces always keep every tick.
const MAX_TICKS: i64 = 700;

/// Inclusive `(start, end)` pieces, cut on the checkpoint grid.
fn split(start: i64, end: i64, tick: i64) -> Vec<(i64, i64)> {
    if tick <= 0 || CHECKPOINT_US % tick != 0 || MAX_TICKS * tick < CHECKPOINT_US {
        return vec![(start, end)];
    }
    let grid = |value: i64| value.div_euclid(CHECKPOINT_US) * CHECKPOINT_US;
    let step = grid((end - start) / MAX_SEGMENTS + CHECKPOINT_US - 1)
        .clamp(CHECKPOINT_US, grid(MAX_TICKS * tick));
    let mut pieces = Vec::new();
    let mut from = start;
    let mut cut = grid(start) + step;
    while cut < end {
        pieces.push((from, cut));
        from = cut + 1;
        cut += step;
    }
    pieces.push((from, end));
    pieces
}

fn sum(mut left: NavTotals, right: NavTotals) -> NavTotals {
    left.add(right);
    left
}

/// Continue every piece's points from where the previous piece ended. A series
/// absent from a piece stayed flat there.
fn join_points<'a>(
    pieces: &'a [NavTimelineReport],
    series: impl Fn(&'a NavTimelineReport) -> Option<&'a [NavTimelinePoint]>,
    mut samples: sampling::Samples,
) -> (Vec<NavTimelinePoint>, bool) {
    let mut base = NavTotals::default();
    for (index, piece) in pieces.iter().enumerate() {
        let own = series(piece);
        let mut last = NavTotals::default();
        for (at, tick) in piece.points.iter().enumerate().skip(usize::from(index > 0)) {
            let mut point = own.map_or(
                NavTimelinePoint {
                    ts_us: tick.ts_us,
                    ..Default::default()
                },
                |points| points[at],
            );
            last = point.totals;
            point.totals = sum(base, point.totals);
            samples.push(point);
        }
        base = sum(base, last);
    }
    let count = samples.len();
    let points = samples.finish();
    let sampled = points.len() < count;
    (points, sampled)
}

impl NavTimelineCache {
    /// [`Self::rebuild_from_minute_reader`] using every analysis thread. Each
    /// piece gets its own reader from `reader`.
    pub fn rebuild_from_minute_reader_parallel<R>(
        &self,
        request: NavTimelineRequest,
        allocation: bool,
        reader: impl Fn() -> R + Sync,
    ) -> Result<NavTimelineReport>
    where
        R: FnMut(&str, i16, i64) -> Result<Option<f64>>,
    {
        let start = self.resolve_timeline_window(&request, allocation)?.0;
        let end = request.end_ts_us;
        let tick = request.tick_interval_us.unwrap_or(NAV_TICK_INTERVAL_US);
        let whole = |request| {
            self.rebuild_from_minute_reader(request, allocation, reader())
                .map(Arc::unwrap_or_clone)
        };
        // Symbol selection is validated against the complete window.
        if !request.selected_symbols.is_empty() || end <= start {
            return whole(request);
        }
        let pieces = split(start, end, tick);
        if pieces.len() == 1 {
            return whole(request);
        }
        crate::analysis::run(|| {
            let pieces = pieces
                .into_par_iter()
                .with_max_len(1)
                .map(|(from, to)| {
                    whole(NavTimelineRequest {
                        start_ts_us: Some(from),
                        end_ts_us: to,
                        max_points: usize::MAX,
                        ..request.clone()
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            join(pieces, start, tick, request.max_points)
        })
    }
}

impl NavTimelineCache {
    /// [`Self::estimate_funding_records`] over consecutive pieces in parallel.
    /// Settlements are independent, so the pieces' records simply follow.
    pub fn estimate_funding_parallel(
        &self,
        report: &NavTimelineReport,
        allocation: bool,
        rates: &BTreeMap<String, Arc<Vec<crate::funding_rates::FundingRate>>>,
    ) -> Result<crate::funding_rates::FundingEstimateRecords> {
        // Each piece looks only at its own settlements: scanning every rate for
        // every piece costs far more than the estimate itself.
        let ordered = rates
            .values()
            .all(|rows| rows.is_sorted_by_key(|r| r.ts_us));
        ensure!(ordered, "funding rates are not in time order");
        let estimate = |(from, to): (i64, i64)| {
            // A regular settlement counts at its full hour, up to an hour earlier.
            let own: BTreeMap<_, _> = rates
                .iter()
                .filter_map(|(symbol, rows)| {
                    let first = rows.partition_point(|r| r.ts_us < from);
                    let last = rows.partition_point(|r| r.ts_us <= to + 3_600_000_000);
                    (first < last).then(|| (symbol.clone(), Arc::new(rows[first..last].to_vec())))
                })
                .collect();
            let scope = NavTimelineReport {
                start_ts_us: from,
                end_ts_us: to,
                selected_source_ids: report.selected_source_ids.clone(),
                selected_symbols: own
                    .keys()
                    .filter(|symbol| report.selected_symbols.contains(symbol))
                    .cloned()
                    .collect(),
                ..Default::default()
            };
            self.estimate_funding_records(&scope, allocation, &own)
        };
        let pieces = split(report.start_ts_us, report.end_ts_us, NAV_TICK_INTERVAL_US);
        let measured = crate::analysis::run(|| {
            pieces
                .into_par_iter()
                .with_max_len(1)
                .map(estimate)
                .collect::<Result<Vec<_>>>()
        })?;
        let mut all = crate::funding_rates::FundingEstimateRecords::default();
        for piece in measured {
            all.records.extend(piece.records);
            all.skipped_settlements += piece.skipped_settlements;
            for (symbol, count) in piece.skipped_by_symbol {
                *all.skipped_by_symbol.entry(symbol).or_default() += count;
            }
        }
        Ok(all)
    }
}

/// One charged fill: its size is split between the strategies that own it.
pub struct ChargedFill<'a> {
    pub ts_us: i64,
    pub symbol: &'a str,
    pub maker: bool,
    pub notional: f64,
    pub owners: Vec<(String, f64)>,
}

impl NavTimelineCache {
    /// Every fill that pays a fee, with the ownership the strategy curves use.
    pub fn visit_charged_fills(
        &self,
        source_id: &str,
        mut visit: impl FnMut(ChargedFill<'_>),
    ) -> Result<()> {
        let source = self
            .sources
            .get(&(source_id.to_owned(), true))
            .context("NAV source unavailable")?;
        for fill in &source.prepared.fill_events {
            if matches!(fill.liquidity, LiquidityRole::InternalCross) {
                continue;
            }
            let owners = fill
                .allocations()?
                .filter(|(name, _)| {
                    !(source.prepared.strategy_allocation_active && is_system_position_close(name))
                })
                .map(|(name, quantity)| (name, fill.event.price * quantity))
                .collect();
            visit(ChargedFill {
                ts_us: fill.fill_ts_us(),
                symbol: &fill.event.symbol,
                maker: matches!(fill.liquidity, LiquidityRole::Maker),
                notional: fill.event.price * fill.event.amount_update,
                owners,
            });
        }
        Ok(())
    }
}

fn join(
    pieces: Vec<NavTimelineReport>,
    start: i64,
    tick: i64,
    max_points: usize,
) -> Result<NavTimelineReport> {
    let end = pieces.last().context("no NAV pieces")?.end_ts_us;
    // Ticks of all series of a piece coincide, or the pieces cannot be joined.
    for piece in &pieces {
        let ticks = piece.points.len();
        ensure!(
            piece.symbol_points.iter().all(|s| s.points.len() == ticks)
                && piece
                    .strategy_points
                    .iter()
                    .all(|s| s.points.len() == ticks),
            "NAV piece was sampled"
        );
    }
    let samples = |max| sampling::Samples::new(start, end, tick, max);
    let series_limit = max_points.clamp(100, 800);
    let names = |list: fn(&NavTimelineReport) -> Vec<&str>| {
        pieces
            .iter()
            .flat_map(list)
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
    };
    let symbol_names = names(|p| p.symbol_points.iter().map(|s| s.symbol.as_str()).collect());
    let strategy_names = names(|p| {
        p.strategy_points
            .iter()
            .map(|s| s.strategy.as_str())
            .collect()
    });
    let (points, mut sampled) = join_points(
        &pieces,
        |piece| Some(&piece.points),
        samples(max_points.max(2)),
    );
    let symbol_rows = symbol_names
        .par_iter()
        .map(|name| {
            let own = |piece: &'_ NavTimelineReport| {
                piece.symbol_points.iter().position(|s| s.symbol == *name)
            };
            let (points, sampled) = join_points(
                &pieces,
                |piece| own(piece).map(|at| piece.symbol_points[at].points.as_slice()),
                samples(series_limit),
            );
            let symbol = name.clone();
            (SymbolNavTimeline { symbol, points }, sampled)
        })
        .collect::<Vec<_>>();
    let strategy_rows = strategy_names
        .par_iter()
        .map(|name| {
            let own = |piece: &'_ NavTimelineReport| {
                piece
                    .strategy_points
                    .iter()
                    .position(|s| s.strategy == *name)
            };
            let (points, sampled) = join_points(
                &pieces,
                |piece| own(piece).map(|at| piece.strategy_points[at].points.as_slice()),
                samples(series_limit),
            );
            let last = pieces
                .last()
                .and_then(|p| Some(&p.strategy_points[own(p)?]));
            let row = StrategyNavTimeline {
                strategy: name.clone(),
                symbol_count: last.map_or(0, |s| s.symbol_count),
                gross_position_value_quote: last.map_or(0.0, |s| s.gross_position_value_quote),
                net_position_value_quote: last.map_or(0.0, |s| s.net_position_value_quote),
                summary: points.last().map(|p| p.totals).unwrap_or_default(),
                points,
            };
            (row, sampled)
        })
        .collect::<Vec<_>>();
    sampled |= symbol_rows.iter().any(|row| row.1) || strategy_rows.iter().any(|row| row.1);

    let mut totals = BTreeMap::<String, NavTotals>::new();
    let mut summary = NavTotals::default();
    let mut cta_summary = NavTotals::default();
    for piece in &pieces {
        summary.add(piece.summary);
        cta_summary.add(piece.cta_summary);
        for row in &piece.symbols {
            totals
                .entry(row.symbol.clone())
                .or_default()
                .add(row.totals);
        }
    }
    let mut report = pieces.into_iter().next_back().expect("checked above");
    for row in &mut report.symbols {
        row.totals = totals.remove(&row.symbol).unwrap_or_default().cleaned();
    }
    ensure!(totals.is_empty(), "a symbol disappeared between NAV pieces");
    report.start_ts_us = start;
    report.summary = summary.cleaned();
    report.cta_summary = cta_summary.cleaned();
    report.points = points;
    report.symbol_points = symbol_rows.into_iter().map(|row| row.0).collect();
    report.available_strategies = strategy_names;
    report.strategy_points = strategy_rows.into_iter().map(|row| row.0).collect();
    report.sampled = sampled;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_cover_every_microsecond_once_and_never_exceed_the_sampling_limit() {
        const HOUR: i64 = 3_600_000_000;
        for (start, end, tick) in [
            (5, 3 * HOUR, HOUR),
            (HOUR + 7, 40 * HOUR, HOUR / 4),
            (12 * HOUR, 24 * HOUR, HOUR),
            (3 * HOUR + 1, 9_999 * HOUR + 5, HOUR),
            (0, 200_000 * HOUR, HOUR),
        ] {
            let pieces = split(start, end, tick);
            assert_eq!(pieces[0].0, start);
            assert_eq!(pieces.last().unwrap().1, end);
            for pair in pieces.windows(2) {
                assert_eq!(pair[0].1 + 1, pair[1].0);
                assert_eq!(pair[0].1 % CHECKPOINT_US, 0);
            }
            assert!(pieces.iter().all(|(a, b)| a <= b && (b - a) / tick < 780));
        }
        assert_eq!(split(0, 99 * HOUR, 7).len(), 1);
    }
}

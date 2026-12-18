//! Project already-priced factual strategy curves at the theoretical cutoff.
//! Never cache a factual generation in the independent theoretical cache.
use super::*;
use crate::theoretical_nav::{StrategyNav, StrategyWindows, TheoreticalNavPoint};

fn actual_point(ts_us: i64, totals: nav::NavTotals) -> TheoreticalNavPoint {
    TheoreticalNavPoint {
        ts_us,
        nav_change_before_fee_quote: totals.nav_change_before_fee_quote,
        nav_change_after_fee_quote: totals.nav_change_after_fee_quote,
        estimated_trading_fee_quote: totals.estimated_trading_fee_quote,
    }
}

pub(super) fn attach(
    rows: &mut [StrategyNav],
    report: &nav::NavTimelineReport,
    start: i64,
    end: i64,
) {
    let [source] = report.selected_source_ids.as_slice() else {
        return;
    };
    let actual: BTreeMap<_, _> = report
        .strategy_points
        .iter()
        .filter(|s| nav::is_cta_strategy(&s.strategy))
        .map(|s| (s.strategy.as_str(), s))
        .collect();
    let aligned = report.aligned_strategy_summaries.get(&end);
    let unallocated = report.has_unallocated_opening_inventory();
    for row in rows.iter_mut().filter(|row| &row.source_id == source) {
        row.actual_points.clear();
        let unavailable = if report.start_ts_us != start
            || report.end_ts_us < end
            || report.valuation != nav::minute_marks::VALUATION
        {
            Some("缺少相同区间的实际分钟估值")
        } else if unallocated {
            Some("期初仓位尚未分配到策略")
        } else if let Some(series) = actual.get(row.binding_name.as_str()) {
            let terminal = if report.end_ts_us == end {
                Some(series.summary)
            } else {
                aligned.and_then(|m| m.get(&row.binding_name).map(|s| s.totals))
            };
            if let Some(totals) = terminal {
                // Keep factual samples at their own exact timestamps. The
                // account sampler may not have retained the alignment tick.
                let n = series.points.partition_point(|p| p.ts_us < end);
                row.actual_points.reserve_exact(n + 1);
                row.actual_points.extend(
                    series.points[..n]
                        .iter()
                        .map(|p| actual_point(p.ts_us, p.totals)),
                );
                row.actual_points.push(actual_point(end, totals));
                None
            } else {
                Some("缺少同一截止时刻的实际净值")
            }
        } else {
            Some("未找到该绑定的实际策略记录")
        };
        row.actual_unavailable_reason = unavailable.map(str::to_owned);
    }
}

// Only the factual projection may add actual-only rows. A flat theoretical
// inventory provides no sampled strategy curve to compare or subtract.
pub(super) fn attach_configured(
    rows: &mut Vec<StrategyNav>,
    report: &nav::NavTimelineReport,
    start: i64,
    end: i64,
    configured: impl Fn(&str, &str) -> bool,
) {
    let [source] = report.selected_source_ids.as_slice() else {
        return;
    };
    if report.start_ts_us == start
        && report.end_ts_us >= end
        && report.valuation == nav::minute_marks::VALUATION
        && !report.has_unallocated_opening_inventory()
    {
        let existing: BTreeSet<_> = rows
            .iter()
            .filter(|r| &r.source_id == source)
            .map(|r| r.binding_name.clone())
            .collect();
        for series in &report.strategy_points {
            let name = &series.strategy;
            if existing.contains(name) || !nav::is_cta_strategy(name) || !configured(source, name) {
                continue;
            }
            let active = if report.end_ts_us == end {
                series.symbol_count > 0
                    || series.gross_position_value_quote != 0.0
                    || series.summary != nav::NavTotals::default()
            } else {
                let Some(summary) = report
                    .aligned_strategy_summaries
                    .get(&end)
                    .and_then(|m| m.get(name))
                else {
                    continue;
                };
                summary.has_position || summary.totals != nav::NavTotals::default()
            };
            if active
                || series
                    .points
                    .iter()
                    .any(|p| p.ts_us <= end && p.totals != nav::NavTotals::default())
            {
                rows.push(StrategyNav {
                    source_id: source.clone(),
                    binding_name: name.clone(),
                    ..Default::default()
                });
            }
        }
    }
    attach(rows, report, start, end);
}

pub(super) async fn project(
    references: &mut [crate::theoretical_nav::TheoreticalNavTimeline],
    windows: &StrategyWindows,
    allocation: bool,
    report: &nav::NavTimelineReport,
    comparisons: &BTreeMap<i64, Arc<nav::NavTimelineReport>>,
    cache: &Arc<nav::NavTimelineCache>,
    request: &nav::NavTimelineRequest,
    store: &Arc<crate::kline::KlineStore>,
) {
    let start = report.start_ts_us;
    if windows.sources().next().is_none() {
        return;
    }
    let configured = |source: &str, binding: &str| windows.includes(source, binding);
    for reference in references.iter_mut() {
        let Some(end) = reference.latest_point_ts_us else {
            continue;
        };
        let rows = &mut reference.strategies;
        if !allocation {
            for row in rows {
                row.actual_unavailable_reason = Some("切换到策略净值查看实际对比".into());
            }
            continue;
        }
        if report.selected_source_ids.len() == 1 {
            // Both the normal response and the browser overlay already have
            // an aligned factual replay for account execution slippage.
            let aligned = comparisons.get(&end).map_or(report, Arc::as_ref);
            attach_configured(rows, aligned, start, end, configured);
        }
    }
    if !allocation || report.selected_source_ids.len() <= 1 {
        return;
    }
    // A combined report folds identical strategy names across sources. One
    // bounded query per distinct source/cutoff serves all its bindings.
    let mut scopes = BTreeSet::new();
    for r in references.iter() {
        if let Some(end) = r.latest_point_ts_us {
            for source in windows.sources() {
                if report.selected_source_ids.contains(source) {
                    scopes.insert((source.clone(), end));
                }
            }
        }
    }
    for (source, end) in scopes {
        let aligned = cache
            .rebuild_priced(
                nav::NavTimelineRequest {
                    selected_source_ids: vec![source.clone()],
                    start_ts_us: Some(start),
                    end_ts_us: end,
                    ..request.clone()
                },
                true,
                store.clone(),
            )
            .await;
        for r in references
            .iter_mut()
            .filter(|r| r.latest_point_ts_us == Some(end))
        {
            match &aligned {
                Ok(report) => attach_configured(&mut r.strategies, report, start, end, configured),
                Err(_) => {
                    for row in r
                        .strategies
                        .iter_mut()
                        .filter(|row| row.source_id == source)
                    {
                        row.actual_unavailable_reason = Some("该账户的实际分钟估值暂不可用".into());
                    }
                }
            }
        }
    }
}

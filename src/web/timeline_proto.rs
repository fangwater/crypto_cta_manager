//! Browser-only projection. Financial reconstruction and export reports stay intact.
use std::collections::BTreeMap;

use anyhow::{Context, Result};
use prost::Message;
use serde::Deserialize;
use serde_json::{Value, json};

use super::TimelineSnapshot;
use crate::nav::{NavTimelinePoint, NavTotals};

pub(super) mod wire {
    include!(concat!(env!("OUT_DIR"), "/cta.nav.rs"));
}
pub(crate) use wire::CurveKind;
use wire::{Column, Curve, Metric, TimeAxis, Timeline};

pub(crate) const CONTENT_TYPE: &str = "application/x-protobuf";

pub(super) fn compressible(
    _: axum::http::StatusCode,
    _: axum::http::Version,
    headers: &axum::http::HeaderMap,
    _: &axum::http::Extensions,
) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .is_some_and(|value| value == CONTENT_TYPE)
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum View {
    #[default]
    Portfolio,
    Symbols,
    /// Domestic futures: contracts summed by sector.
    Sectors,
    Strategies,
    Theoretical,
}

fn proto_value(value: Value) -> prost_types::Value {
    use prost_types::value::Kind;
    prost_types::Value {
        kind: Some(match value {
            Value::Null => Kind::NullValue(0),
            Value::Bool(v) => Kind::BoolValue(v),
            Value::Number(v) => Kind::NumberValue(v.as_f64().expect("finite report number")),
            Value::String(v) => Kind::StringValue(v),
            Value::Array(v) => Kind::ListValue(prost_types::ListValue {
                values: v.into_iter().map(proto_value).collect(),
            }),
            Value::Object(v) => Kind::StructValue(prost_types::Struct {
                fields: v.into_iter().map(|(k, v)| (k, proto_value(v))).collect(),
            }),
        }),
    }
}

fn funding_metadata(summary: &crate::funding::FundingSummary, before: f64, after: f64) -> Value {
    json!({
        "summary": summary,
        "total_nav_before_fee_quote": before,
        "total_nav_after_fee_quote": after,
        "points": [],
        // The browser uses the aggregate and coverage, never individual income records.
        "records": [],
        "records_sampled": false,
    })
}

fn point_active(point: &NavTimelinePoint) -> bool {
    point.gross_position_value_quote != 0.0
        || point.net_position_value_quote != 0.0
        || point.totals != NavTotals::default()
}

fn metadata(snapshot: &TimelineSnapshot, view: View) -> Value {
    let mut result = json!({
        "generated_at_us": snapshot.generated_at_us,
        "generation_duration_ms": snapshot.generation_duration_ms,
        "execution_slippage": snapshot.execution_slippage,
        "theoretical": snapshot.theoretical.iter().map(|r| json!({
            "valuation": r.valuation,
            "execution_model": r.execution_model,
            "execution_window_secs": r.execution_window_secs,
            "strategies": r.strategies.iter().map(|row| json!({
                "source_id": row.source_id,
                "binding_name": row.binding_name,
                "twap_minutes": row.twap_minutes,
                "opening_twap_minutes": row.opening_twap_minutes,
                "actual_points": [],
                "actual_unavailable_reason": row.actual_unavailable_reason,
                "points": [],
            })).collect::<Vec<_>>(),
            "price_basis": r.price_basis,
            "fee_basis": r.fee_basis,
            "available_from_us": r.available_from_us,
            "latest_point_ts_us": r.latest_point_ts_us,
            "sampled": r.sampled,
            "loading": r.loading,
            "unavailable_reason": r.unavailable_reason,
            "provisional_window_count": r.provisional_window_count,
            "missing_price_count": r.missing_price_count,
            "legacy_fee_delta_count": r.legacy_fee_delta_count,
            "zero_volume_skipped_sample_count": r.zero_volume_skipped_sample_count,
            "zero_volume_fallback_sample_count": r.zero_volume_fallback_sample_count,
            "points": [],
        })).collect::<Vec<_>>(),
    });
    if view == View::Theoretical {
        return result;
    }
    let report = &snapshot.report;
    let funding = &snapshot.estimated_funding;
    result["report"] = json!({
        "valuation": report.valuation,
        "earliest_start_ts_us": report.earliest_start_ts_us,
        "start_ts_us": report.start_ts_us,
        "end_ts_us": report.end_ts_us,
        "selected_source_ids": report.selected_source_ids,
        "available_symbols": report.available_symbols,
        "selected_symbols": report.selected_symbols,
        "available_strategies": report.available_strategies,
        "summary": report.summary,
        "symbols": report.symbols,
        "sampled": report.sampled,
        "points": [],
        "symbol_points": [],
        "strategy_points": report.strategy_points.iter().map(|r| {
            let has_funding = funding.strategies.iter().filter(|f| f.strategy == r.strategy)
                .any(|f| f.income_quote != 0.0
                    || f.income_by_asset.values().any(|v| *v != 0.0)
                    || f.points.iter().any(|p| p.funding_income_quote != 0.0));
            json!({
                "strategy": r.strategy,
                "symbol_count": r.symbol_count,
                "gross_position_value_quote": r.gross_position_value_quote,
                "net_position_value_quote": r.net_position_value_quote,
                "summary": r.summary,
                "has_activity": has_funding || r.symbol_count != 0
                    || r.gross_position_value_quote != 0.0
                    || r.net_position_value_quote != 0.0
                    || r.summary != NavTotals::default()
                    || r.points.iter().any(point_active),
                "points": [],
            })
        }).collect::<Vec<_>>(),
    });
    result["funding"] = funding_metadata(
        &snapshot.funding.summary,
        snapshot.funding.total_nav_before_fee_quote,
        snapshot.funding.total_nav_after_fee_quote,
    );
    result["estimated_funding"] = json!({
        "reconciliation": funding.reconciliation,
        "loading": funding.loading,
        "unavailable_reason": funding.unavailable_reason,
        "synced_through_ts_us": funding.synced_through_ts_us,
        "income_quote": funding.income_quote,
        "income_by_asset": funding.income_by_asset,
        "total_nav_before_fee_quote": funding.total_nav_before_fee_quote,
        "total_nav_after_fee_quote": funding.total_nav_after_fee_quote,
        "settlement_count": funding.settlement_count,
        "boundary_fill_count": funding.boundary_fill_count,
        "points": [],
        "strategies": funding.strategies.iter().map(|r| json!({
            "strategy": r.strategy,
            "income_quote": r.income_quote,
            "income_by_asset": r.income_by_asset,
            "total_nav_before_fee_quote": r.total_nav_before_fee_quote,
            "total_nav_after_fee_quote": r.total_nav_after_fee_quote,
            "points": [],
        })).collect::<Vec<_>>(),
    });
    result
}

#[derive(Default)]
struct Encoder {
    axes: BTreeMap<Vec<i64>, u32>,
    message: Timeline,
}

impl Encoder {
    fn curve(
        &mut self,
        kind: CurveKind,
        key: String,
        timestamps: Vec<i64>,
        columns: Vec<(Metric, Vec<f64>)>,
    ) {
        if timestamps.is_empty() {
            return;
        }
        let next_axis = self.message.axes.len() as u32;
        let axis = *self.axes.entry(timestamps.clone()).or_insert_with(|| {
            self.message.axes.push(TimeAxis {
                start_us: timestamps[0],
                deltas_us: timestamps.windows(2).map(|t| t[1] - t[0]).collect(),
            });
            next_axis
        });
        let columns = columns
            .into_iter()
            .map(|(metric, mut values)| {
                // Preserve exact double bits, including negative zero and tiny rebates.
                if values.iter().all(|v| v.to_bits() == values[0].to_bits()) {
                    values.truncate(1);
                }
                Column {
                    metric: metric as i32,
                    values,
                }
            })
            .collect();
        self.message.curves.push(Curve {
            kind: kind as i32,
            key,
            axis,
            columns,
        });
    }

    fn actual(&mut self, kind: CurveKind, key: String, points: &[NavTimelinePoint]) {
        let column = |metric, selector: fn(&NavTimelinePoint) -> f64| {
            (metric, points.iter().map(selector).collect())
        };
        self.curve(
            kind,
            key,
            points.iter().map(|p| p.ts_us).collect(),
            vec![
                column(Metric::RealizedBeforeFee, |p| {
                    p.totals.realized_pnl_before_fee_quote
                }),
                column(Metric::FloatingPnl, |p| p.totals.floating_pnl_quote),
                column(Metric::TradingFee, |p| p.totals.estimated_trading_fee_quote),
                column(Metric::NavBeforeFee, |p| {
                    p.totals.nav_change_before_fee_quote
                }),
                column(Metric::NavAfterFee, |p| p.totals.nav_change_after_fee_quote),
                column(Metric::GrossPosition, |p| p.gross_position_value_quote),
                column(Metric::NetPosition, |p| p.net_position_value_quote),
            ],
        );
    }

    fn funding(
        &mut self,
        kind: CurveKind,
        key: String,
        points: &[crate::funding::FundingNavPoint],
    ) {
        self.curve(
            kind,
            key,
            points.iter().map(|p| p.ts_us).collect(),
            vec![
                (
                    Metric::FundingIncome,
                    points.iter().map(|p| p.funding_income_quote).collect(),
                ),
                (
                    Metric::TotalNavBeforeFee,
                    points
                        .iter()
                        .map(|p| p.total_nav_before_fee_quote)
                        .collect(),
                ),
                (
                    Metric::TotalNavAfterFee,
                    points.iter().map(|p| p.total_nav_after_fee_quote).collect(),
                ),
            ],
        );
    }

    fn reference(&mut self, index: usize, points: &[crate::theoretical_nav::TheoreticalNavPoint]) {
        self.theory_curve(CurveKind::Theoretical, index.to_string(), points);
    }

    fn theory_curve(
        &mut self,
        kind: CurveKind,
        key: String,
        points: &[crate::theoretical_nav::TheoreticalNavPoint],
    ) {
        self.curve(
            kind,
            key,
            points.iter().map(|p| p.ts_us).collect(),
            vec![
                (
                    Metric::NavBeforeFee,
                    points
                        .iter()
                        .map(|p| p.nav_change_before_fee_quote)
                        .collect(),
                ),
                (
                    Metric::NavAfterFee,
                    points
                        .iter()
                        .map(|p| p.nav_change_after_fee_quote)
                        .collect(),
                ),
                (
                    Metric::TradingFee,
                    points
                        .iter()
                        .map(|p| p.estimated_trading_fee_quote)
                        .collect(),
                ),
            ],
        );
    }
}

/// Encode native actual and reference curves with the shared browser columns.
pub(crate) fn encode_native_curves(
    metadata: Value,
    curves: Vec<(CurveKind, String, Vec<NavTimelinePoint>)>,
    references: &[crate::native_futures::nav::comparison::Reference],
) -> Result<Vec<u8>> {
    let mut encoder = Encoder::default();
    let Some(prost_types::value::Kind::StructValue(metadata)) = proto_value(metadata).kind else {
        anyhow::bail!("invalid timeline metadata");
    };
    encoder.message.metadata = Some(metadata);
    for (kind, key, points) in curves {
        encoder.actual(kind, key, &points);
    }
    for (index, reference) in references.iter().enumerate() {
        encoder.reference(index, &reference.points);
    }
    Ok(encoder.message.encode_to_vec())
}

pub(super) fn encode(snapshot: &TimelineSnapshot, view: View) -> Result<Vec<u8>> {
    let mut encoder = Encoder::default();
    let meta = proto_value(metadata(snapshot, view));
    let Some(prost_types::value::Kind::StructValue(meta)) = meta.kind else {
        anyhow::bail!("invalid timeline metadata");
    };
    encoder.message.metadata = Some(meta);
    if view != View::Theoretical {
        let report = &snapshot.report;
        encoder.actual(CurveKind::Portfolio, String::new(), &report.points);
        if view == View::Symbols {
            for row in &report.symbol_points {
                // Catalog identity remains available. Only exactly empty curves are omitted.
                if row.points.iter().any(point_active) {
                    encoder.actual(CurveKind::Symbol, row.symbol.clone(), &row.points);
                }
            }
        }
        if view == View::Strategies {
            for row in &report.strategy_points {
                encoder.actual(CurveKind::Strategy, row.strategy.clone(), &row.points);
            }
            for row in &snapshot.estimated_funding.strategies {
                encoder.funding(
                    CurveKind::StrategyFunding,
                    row.strategy.clone(),
                    &row.points,
                );
            }
        }
        encoder.funding(
            CurveKind::ActualFunding,
            String::new(),
            &snapshot.funding.points,
        );
        encoder.funding(
            CurveKind::EstimatedFunding,
            String::new(),
            &snapshot.estimated_funding.points,
        );
    }
    for (index, reference) in snapshot.theoretical.iter().enumerate() {
        encoder.reference(index, &reference.points);
        for (row, strategy) in reference.strategies.iter().enumerate() {
            encoder.theory_curve(
                CurveKind::TheoreticalStrategy,
                format!("{index}/{row}"),
                &strategy.points,
            );
            if !strategy.actual_points.is_empty() {
                encoder.theory_curve(
                    CurveKind::StrategyActual,
                    format!("{index}/{row}"),
                    &strategy.actual_points,
                );
            }
        }
    }
    let mut bytes = Vec::with_capacity(encoder.message.encoded_len());
    encoder
        .message
        .encode(&mut bytes)
        .context("encode browser NAV Protobuf")?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> TimelineSnapshot {
        let point = |ts_us, value: f64| NavTimelinePoint {
            ts_us,
            gross_position_value_quote: value.abs(),
            net_position_value_quote: value,
            totals: NavTotals {
                fill_count: u64::from(value != 0.0),
                realized_pnl_before_fee_quote: value,
                nav_change_before_fee_quote: value,
                nav_change_after_fee_quote: value + 0.000000000001,
                estimated_trading_fee_quote: -0.000000000001,
                ..Default::default()
            },
        };
        let times = [1_794_461_350_179_000, 1_794_462_250_179_000];
        let points = vec![point(times[0], 0.0), point(times[1], 3.125)];
        TimelineSnapshot {
            generated_at_us: times[1],
            generation_duration_ms: 12,
            report: crate::nav::NavTimelineReport {
                valuation: "quantity_fifo_closed_1m_window_delta",
                earliest_start_ts_us: times[0],
                start_ts_us: times[0],
                end_ts_us: times[1],
                selected_source_ids: vec!["account".into()],
                available_symbols: vec!["BTCUSDT".into(), "OLDUSDT".into(), "CARRYUSDT".into()],
                selected_symbols: vec!["BTCUSDT".into(), "OLDUSDT".into(), "CARRYUSDT".into()],
                available_strategies: vec!["alpha".into()],
                summary: points[1].totals,
                symbols: vec![],
                points: points.clone(),
                symbol_points: vec![
                    crate::nav::SymbolNavTimeline {
                        symbol: "BTCUSDT".into(),
                        points: points.clone(),
                    },
                    crate::nav::SymbolNavTimeline {
                        symbol: "OLDUSDT".into(),
                        points: times
                            .map(|ts_us| NavTimelinePoint {
                                ts_us,
                                gross_position_value_quote: 0.0,
                                net_position_value_quote: 0.0,
                                totals: NavTotals::default(),
                            })
                            .to_vec(),
                    },
                    crate::nav::SymbolNavTimeline {
                        symbol: "CARRYUSDT".into(),
                        points: times
                            .map(|ts_us| NavTimelinePoint {
                                ts_us,
                                gross_position_value_quote: 1e-15,
                                net_position_value_quote: -1e-15,
                                totals: NavTotals::default(),
                            })
                            .to_vec(),
                    },
                ],
                strategy_points: vec![crate::nav::StrategyNavTimeline {
                    strategy: "alpha".into(),
                    symbol_count: 1,
                    gross_position_value_quote: 3.125,
                    net_position_value_quote: 3.125,
                    summary: points[1].totals,
                    points,
                }],
                sampled: false,
                cta_summary: Default::default(),
                aligned_cta_summaries: BTreeMap::new(),
                aligned_strategy_summaries: BTreeMap::new(),
            },
            theoretical: vec![Default::default()],
            execution_slippage: vec![Default::default()],
            funding: Default::default(),
            estimated_funding: Default::default(),
        }
    }

    #[test]
    fn strategy_reference_shares_the_account_axis_without_json_point_arrays() {
        use crate::theoretical_nav::{StrategyNav, TheoreticalNavPoint};
        let mut snapshot = snapshot();
        let row = &mut snapshot.theoretical[0];
        row.points = vec![
            TheoreticalNavPoint {
                ts_us: 10,
                ..Default::default()
            },
            TheoreticalNavPoint {
                ts_us: 11,
                nav_change_before_fee_quote: 3.,
                estimated_trading_fee_quote: -0.125,
                nav_change_after_fee_quote: 3.125,
            },
        ];
        row.strategies.push(StrategyNav {
            source_id: "s".into(),
            binding_name: "alpha".into(),
            twap_minutes: [5, 60].into(),
            points: row.points.clone(),
            actual_points: row.points.clone(),
            ..Default::default()
        });
        let meta = metadata(&snapshot, View::Theoretical);
        assert_eq!(meta["theoretical"][0]["strategies"][0]["points"], json!([]));
        assert_eq!(
            meta["theoretical"][0]["strategies"][0]["twap_minutes"],
            json!([5, 60])
        );
        let msg =
            Timeline::decode(encode(&snapshot, View::Theoretical).unwrap().as_slice()).unwrap();
        assert_eq!(msg.axes.len(), 1);
        assert_eq!(msg.curves.len(), 3);
        assert_eq!(msg.curves[2].kind, CurveKind::StrategyActual as i32);
        assert_eq!(msg.curves[2].key, "0/0");
        assert_eq!(msg.curves[1].kind, CurveKind::TheoreticalStrategy as i32);
        assert_eq!(msg.curves[1].key, "0/0");
        assert_eq!(msg.curves[1].columns, msg.curves[0].columns);
    }

    #[test]
    fn comparison_uses_exact_unsampled_cut_and_source_binding() {
        use super::super::strategy_comparison::attach;
        use crate::theoretical_nav::StrategyNav;
        let mut report = snapshot().report;
        report.valuation = crate::nav::minute_marks::VALUATION;
        let start = report.start_ts_us;
        let end = start + 1;
        let value = NavTotals {
            nav_change_before_fee_quote: 7.0,
            estimated_trading_fee_quote: -0.25,
            nav_change_after_fee_quote: 7.25,
            ..Default::default()
        };
        report.aligned_strategy_summaries.insert(
            end,
            BTreeMap::from([(
                "alpha".into(),
                crate::nav::AlignedStrategySummary {
                    totals: value,
                    has_position: true,
                },
            )]),
        );
        let make = |source: &str, binding: &str| StrategyNav {
            source_id: source.into(),
            binding_name: binding.into(),
            ..Default::default()
        };
        let mut rows = [
            make("account", "alpha"),
            make("other", "alpha"),
            make("account", "missing"),
        ];
        attach(&mut rows, &report, start, end);
        assert_eq!(rows[0].actual_points.len(), 2);
        let last = rows[0].actual_points.last().unwrap();
        assert_eq!(
            (
                last.ts_us,
                last.nav_change_after_fee_quote,
                last.estimated_trading_fee_quote
            ),
            (end, 7.25, -0.25)
        );
        assert!(rows[1].actual_points.is_empty());
        assert!(rows[2].actual_points.is_empty() && rows[2].actual_unavailable_reason.is_some());
        report.aligned_strategy_summaries.clear();
        attach(&mut rows, &report, start, end);
        assert!(rows[0].actual_points.is_empty() && rows[0].actual_unavailable_reason.is_some());
    }

    #[test]
    fn actual_only_rows_use_exact_position_or_activity_and_have_no_theory_curve() {
        use super::super::strategy_comparison::attach_configured;
        let mut snapshot = snapshot();
        let report = &mut snapshot.report;
        let start = report.start_ts_us;
        let cut = start + 1;
        // The fixture normally includes a tiny rebate at the first point.
        // This case has no activity at all until after the cutoff.
        report.strategy_points[0].points[0].totals = NavTotals::default();
        let end = report.end_ts_us;
        let rows = &mut snapshot.theoretical[0].strategies;
        let configured = |source: &str, name: &str| source == "account" && name == "alpha";
        report
            .aligned_strategy_summaries
            .insert(cut, BTreeMap::from([("alpha".into(), Default::default())]));
        attach_configured(rows, report, start, cut, configured);
        assert!(
            rows.is_empty(),
            "later position must not leak into the cutoff"
        );
        report
            .aligned_strategy_summaries
            .get_mut(&cut)
            .unwrap()
            .get_mut("alpha")
            .unwrap()
            .has_position = true;
        attach_configured(rows, report, start, cut, configured);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].actual_points.last().unwrap().ts_us, cut);
        assert!(rows[0].points.is_empty());
        rows.clear();
        attach_configured(rows, report, start, end, |_, _| false);
        assert!(rows.is_empty());
        report.strategy_points[0].symbol_count = 0;
        report.strategy_points[0].gross_position_value_quote = 0.;
        attach_configured(rows, report, start, end, configured);
        attach_configured(rows, report, start, end, configured);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]
                .actual_points
                .last()
                .unwrap()
                .nav_change_before_fee_quote,
            3.125
        );
        let msg =
            Timeline::decode(encode(&snapshot, View::Theoretical).unwrap().as_slice()).unwrap();
        assert_eq!(msg.curves.len(), 1);
        assert_eq!(msg.curves[0].kind, CurveKind::StrategyActual as i32);
    }

    #[test]
    #[ignore = "timed factual projection and browser encoding"]
    fn benchmark_strategy_comparison() {
        use super::super::strategy_comparison::attach;
        use crate::theoretical_nav::{StrategyNav, TheoreticalNavPoint};
        use std::time::Instant;
        let mut snapshot = snapshot();
        let report = &mut snapshot.report;
        report.valuation = crate::nav::minute_marks::VALUATION;
        let start = report.start_ts_us;
        let end = start + 799 * 60_000_000;
        report.end_ts_us = end;
        let mut sample = report.strategy_points.remove(0);
        sample.points = (0..800)
            .map(|i| NavTimelinePoint {
                ts_us: start + i * 60_000_000,
                totals: NavTotals {
                    nav_change_before_fee_quote: i as f64,
                    estimated_trading_fee_quote: i as f64 * 0.01,
                    nav_change_after_fee_quote: i as f64 * 0.99,
                    ..Default::default()
                },
                ..Default::default()
            })
            .collect();
        sample.summary = sample.points.last().unwrap().totals;
        for i in 0..100 {
            let name = format!("strategy-{i}");
            report
                .strategy_points
                .push(crate::nav::StrategyNavTimeline {
                    strategy: name.clone(),
                    ..sample.clone()
                });
            snapshot.theoretical[0].strategies.push(StrategyNav {
                source_id: "account".into(),
                binding_name: name,
                twap_minutes: [60].into(),
                points: sample
                    .points
                    .iter()
                    .map(|p| TheoreticalNavPoint {
                        ts_us: p.ts_us,
                        nav_change_before_fee_quote: p.totals.nav_change_before_fee_quote,
                        nav_change_after_fee_quote: p.totals.nav_change_after_fee_quote,
                        estimated_trading_fee_quote: p.totals.estimated_trading_fee_quote,
                    })
                    .collect(),
                ..Default::default()
            });
        }
        for i in 0..21 {
            let rows = &mut snapshot.theoretical[0].strategies;
            for row in rows.iter_mut() {
                row.actual_points = Vec::new();
            }
            let t = Instant::now();
            let base = encode(&snapshot, View::Theoretical).unwrap();
            let base_us = t.elapsed().as_micros();
            let t = Instant::now();
            attach(
                &mut snapshot.theoretical[0].strategies,
                &snapshot.report,
                start,
                end,
            );
            let joined = t.elapsed().as_micros();
            let t = Instant::now();
            let paired = encode(&snapshot, View::Theoretical).unwrap();
            let paired_us = t.elapsed().as_micros();
            assert_eq!(
                snapshot.theoretical[0].strategies[99].actual_points.len(),
                800
            );
            eprintln!(
                "iteration={i} base_us={base_us} join_us={joined} paired_us={paired_us} extra_bytes={}",
                paired.len() - base.len()
            );
        }
    }

    #[test]
    fn views_share_exact_axes_and_keep_carried_dust_and_rebates() {
        let snapshot = snapshot();
        let symbols =
            Timeline::decode(encode(&snapshot, View::Symbols).unwrap().as_slice()).unwrap();
        assert_eq!(symbols.axes.len(), 1);
        assert_eq!(symbols.axes[0].start_us, snapshot.report.start_ts_us);
        assert_eq!(symbols.axes[0].deltas_us, [900_000_000]);
        let names = symbols
            .curves
            .iter()
            .filter(|c| c.kind == CurveKind::Symbol as i32)
            .map(|c| c.key.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["BTCUSDT", "CARRYUSDT"]);
        let fee = symbols.curves[0]
            .columns
            .iter()
            .find(|c| c.metric == Metric::TradingFee as i32)
            .unwrap();
        assert_eq!(fee.values, [-1e-12]);
        let nav = symbols.curves[0]
            .columns
            .iter()
            .find(|c| c.metric == Metric::NavAfterFee as i32)
            .unwrap();
        assert_eq!(
            nav.values[1].to_bits(),
            snapshot.report.points[1]
                .totals
                .nav_change_after_fee_quote
                .to_bits()
        );
        let portfolio =
            Timeline::decode(encode(&snapshot, View::Portfolio).unwrap().as_slice()).unwrap();
        assert_eq!(portfolio.curves.len(), 1);
        assert!(
            metadata(&snapshot, View::Portfolio)["report"]["strategy_points"][0]["has_activity"]
                .as_bool()
                .unwrap()
        );
        let theory =
            Timeline::decode(encode(&snapshot, View::Theoretical).unwrap().as_slice()).unwrap();
        assert!(theory.curves.is_empty());
        assert!(!theory.metadata.unwrap().fields.contains_key("report"));
    }

    #[test]
    fn protobuf_fixture_for_browser_and_corrupt_payload_checks() {
        let snapshot = snapshot();
        // Optional fixture generation lets the independent browser decoder verify this encoder.
        if let Ok(dir) = std::env::var("CTA_NAV_PROTO_FIXTURES") {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                format!("{dir}/timeline.pb"),
                encode(&snapshot, View::Symbols).unwrap(),
            )
            .unwrap();
            std::fs::write(
                format!("{dir}/timeline.json"),
                serde_json::to_vec(&snapshot).unwrap(),
            )
            .unwrap();
        }
        assert!(Timeline::decode([0xff].as_slice()).is_err());
    }

    #[tokio::test]
    async fn protobuf_response_is_gzip_compressed_and_financial_bytes_round_trip() {
        use axum::{Router, routing::get};
        use std::io::Read;
        use tower_http::compression::{
            CompressionLayer,
            predicate::{DefaultPredicate, Predicate},
        };
        let expected = encode(&snapshot(), View::Symbols).unwrap();
        let payload = expected.clone();
        let app = Router::new()
            .route(
                "/timeline",
                get(move || {
                    let payload = payload.clone();
                    async move {
                        (
                            [
                                (axum::http::header::CONTENT_TYPE, CONTENT_TYPE),
                                (axum::http::header::VARY, "Accept"),
                            ],
                            payload,
                        )
                    }
                }),
            )
            .layer(
                CompressionLayer::new()
                    .gzip(true)
                    .compress_when(DefaultPredicate::new().and(compressible)),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{addr}/timeline"))
            .header("Accept-Encoding", "gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.headers()["content-encoding"], "gzip");
        let vary = response
            .headers()
            .get_all("vary")
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect::<Vec<_>>()
            .join(",");
        assert!(vary.contains("Accept"));
        assert!(vary.to_lowercase().contains("accept-encoding"));
        let compressed = response.bytes().await.unwrap();
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(compressed.as_ref())
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, expected);
        task.abort();
    }

    #[tokio::test]
    async fn protobuf_handler_preserves_source_permissions_and_theory_is_an_overlay() {
        use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
        let (_dir, state, id, start, end) = super::super::tests::timeline_test_state(90);
        let query = || super::super::TimelineQuery {
            start_ms: Some(start / 1000),
            end_ms: Some(end / 1000),
            source_ids: Some(id.clone()),
            include_theoretical: Some(false),
            view: Some(View::Theoretical),
            ..Default::default()
        };
        let headers =
            HeaderMap::from_iter([(header::ACCEPT, HeaderValue::from_static(CONTENT_TYPE))]);
        let denied = super::super::browser_timeline_response(
            state.clone(),
            query(),
            true,
            Default::default(),
            headers.clone(),
        )
        .await
        .unwrap_or_else(|error| panic!("permission response failed: {}", error.0));
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        let response = super::super::browser_timeline_response(
            state,
            query(),
            true,
            std::collections::BTreeSet::from([id]),
            headers,
        )
        .await
        .unwrap_or_else(|error| panic!("overlay response failed: {}", error.0));
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], CONTENT_TYPE);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let message = Timeline::decode(bytes.as_ref()).unwrap();
        let fields = message.metadata.unwrap().fields;
        assert!(!fields.contains_key("report"));
        assert!(!fields.contains_key("funding"));
        assert!(!fields.contains_key("estimated_funding"));
        assert!(fields.contains_key("theoretical"));
    }
}

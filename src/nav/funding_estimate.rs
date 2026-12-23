//! Reuse the same validated fills, snapshot choice and strategy ownership as NAV.
use super::*;
use crate::funding_rates::{
    FundingEstimateRecord, FundingEstimateRecords, FundingRate, supported_symbol,
};
use sha2_resume::{Digest, Sha256, digest::common::hazmat::SerializableState};

const BOUNDARY_US: i64 = 15_000_000;

/// Resumable, disposable SHA state at completed daily cutoffs. A digest alone
/// cannot resume a cumulative hash after recent history has been discarded.
/// Keep only one small state per day; ownership inputs are hashed separately.
#[derive(Debug)]
pub(super) struct DailyPrefixes {
    seed: [u8; 32],
    prefixes: BTreeMap<i64, Sha256>,
    fingerprints: BTreeMap<i64, String>,
}

fn fingerprint_seed(prepared: &PreparedSourceEvents) -> Result<Sha256> {
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&prepared.snapshot_ts_us)?);
    for (key, state) in &prepared.initial_states {
        hash.update(serde_json::to_vec(&(
            key,
            state.fifo.long_quantity(1.0),
            state.fifo.short_quantity(1.0),
        ))?);
    }
    for (key, state) in &prepared.initial_strategy_states {
        hash.update(serde_json::to_vec(&(
            key,
            state.fifo.long_quantity(1.0),
            state.fifo.short_quantity(1.0),
        ))?);
    }
    Ok(hash)
}

fn fingerprint_fill(hash: &mut Sha256, fill: &PreparedFill) {
    let e = &fill.event;
    let (key, owner) = (e.record_key(), e.from_key_text.text());
    for text in [key.as_str(), e.symbol.as_str(), owner.as_ref()] {
        hash.update((text.len() as u64).to_be_bytes());
        hash.update(text.as_bytes());
    }
    hash.update(fill.fill_ts_us().to_be_bytes());
    hash.update(e.venue_code.to_be_bytes());
    hash.update(e.side_code.to_be_bytes());
    hash.update(e.order_type_code.to_be_bytes());
    hash.update(e.amount_update.to_bits().to_be_bytes());
}

#[derive(Serialize, Deserialize)]
pub(super) struct SavedPrefixes {
    seed: [u8; 32],
    states: BTreeMap<i64, Vec<u8>>,
}

impl DailyPrefixes {
    pub(super) fn save_before(&self, boundary: i64) -> SavedPrefixes {
        SavedPrefixes {
            seed: self.seed,
            states: self
                .prefixes
                .range(..boundary)
                .map(|(&ts, hash)| (ts, SerializableState::serialize(hash).to_vec()))
                .collect(),
        }
    }

    pub(super) fn restore(
        prepared: &PreparedSourceEvents,
        saved: &SavedPrefixes,
        first: i64,
        boundary: i64,
    ) -> Result<Self> {
        let seed: [u8; 32] = fingerprint_seed(prepared)?.finalize().into();
        anyhow::ensure!(seed == saved.seed, "funding opening changed");
        let mut prefixes = BTreeMap::new();
        for day in (crate::funding_daily::day_start(first)..boundary)
            .step_by(crate::funding_daily::DAY_US as usize)
        {
            let end = day + crate::funding_daily::DAY_US - 1;
            let bytes = saved
                .states
                .get(&end)
                .context("missing daily funding state")?;
            let hash = <Sha256 as SerializableState>::deserialize(bytes.as_slice().try_into()?)?;
            prefixes.insert(end, hash);
        }
        Ok(Self {
            seed,
            prefixes,
            fingerprints: Default::default(),
        })
    }

    pub(super) fn refresh(
        prepared: &PreparedSourceEvents,
        cutoffs: &[i64],
        previous: Option<&Self>,
        changed_from: Option<i64>,
    ) -> Result<Self> {
        anyhow::ensure!(
            cutoffs.windows(2).all(|w| w[0] < w[1]),
            "unordered funding cutoffs"
        );
        let initial = fingerprint_seed(prepared)?;
        let seed: [u8; 32] = initial.clone().finalize().into();
        let previous = previous.filter(|old| old.seed == seed);
        let mut prefixes = BTreeMap::new();
        let mut fingerprints = BTreeMap::new();
        let mut hash = initial;
        let mut after = None;
        let fills = &prepared.fill_events;
        let mut index = 0;
        for &end in cutoffs {
            if changed_from.is_none_or(|changed| end < changed)
                && let Some(prefix) = previous.and_then(|p| p.prefixes.get(&end))
            {
                hash = prefix.clone();
                after = Some(end);
                index = fill_partition_point(fills, |fill| fill.fill_ts_us() <= end);
            } else {
                if let Some(after) = after {
                    index = index.max(fill_partition_point(fills, |fill| {
                        fill.fill_ts_us() <= after
                    }));
                }
                while index < fills.len() && fills[index].fill_ts_us() <= end {
                    fingerprint_fill(&mut hash, &fills[index]);
                    index += 1;
                }
                after = Some(end);
            }
            prefixes.insert(end, hash.clone());
            let mut daily = hash.clone();
            for a in prepared
                .allocations
                .iter()
                .take_while(|a| a.snapshot_ts_us <= end)
            {
                daily.update(serde_json::to_vec(a)?);
            }
            fingerprints.insert(end, hex::encode(daily.finalize()));
        }
        Ok(Self {
            seed,
            prefixes,
            fingerprints,
        })
    }

    pub(super) fn fingerprints(&self) -> BTreeMap<i64, String> {
        self.fingerprints.clone()
    }
}

impl NavTimelineCache {
    /// Fingerprint funding quantity inputs at daily cutoffs in one ordered pass.
    /// Late fills and audited ownership corrections invalidate affected daily fees.
    pub fn funding_daily_fingerprints(
        &self,
        source_id: &str,
        cutoffs: &[i64],
    ) -> Result<BTreeMap<i64, String>> {
        if let Some(known) = self.funding_fingerprints.get(source_id) {
            if cutoffs.iter().all(|t| known.contains_key(t)) {
                return Ok(cutoffs.iter().map(|t| (*t, known[t].clone())).collect());
            }
        }
        if self.needs_history(&[source_id.to_owned()], None) {
            let _budget = daily::replay_lock();
            return self
                .restore_window(
                    &[source_id.to_owned()],
                    None,
                    cutoffs.iter().copied().max().unwrap_or(i64::MIN),
                    true,
                )?
                .funding_daily_fingerprints(source_id, cutoffs);
        }
        let source = self
            .sources
            .get(&(source_id.to_owned(), true))
            .context("funding source unavailable")?;
        let mut hash = fingerprint_seed(&source.prepared)?;
        let mut index = 0;
        let fills = &source.prepared.fill_events;
        let mut result = BTreeMap::new();
        for &end in cutoffs {
            while index < fills.len() && fills[index].fill_ts_us() <= end {
                let fill = &fills[index];
                // Millions of fills share the dashboard CPU: hash unambiguous
                // length-prefixed bytes without allocating JSON per fill.
                fingerprint_fill(&mut hash, fill);
                index += 1;
            }
            let mut daily = hash.clone();
            for allocation in source
                .prepared
                .allocations
                .iter()
                .take_while(|a| a.snapshot_ts_us <= end)
            {
                daily.update(serde_json::to_vec(allocation)?);
            }
            result.insert(end, hex::encode(daily.finalize()));
        }
        Ok(result)
    }

    /// Funding needs signed quantities, not a second priced NAV replay. Scope it
    /// to exactly the same immutable anchor used by the cumulative dashboard.
    pub fn cumulative_funding_scope(&self, source_id: &str, end: i64) -> Option<NavTimelineReport> {
        let source = self.sources.get(&(source_id.to_owned(), true))?;
        let start = self.start_ts_us(source_id, end, true)?;
        let selected_symbols = source
            .report
            .symbols
            .iter()
            .map(|s| s.symbol.clone())
            .collect::<Vec<_>>();
        Some(NavTimelineReport {
            valuation: "quantity_fifo_window_delta",
            earliest_start_ts_us: start,
            start_ts_us: start,
            end_ts_us: end,
            selected_source_ids: vec![source_id.to_owned()],
            available_symbols: selected_symbols.clone(),
            selected_symbols,
            available_strategies: Vec::new(),
            summary: source.report.totals,
            symbols: Vec::new(),
            points: Vec::new(),
            symbol_points: Vec::new(),
            strategy_points: Vec::new(),
            sampled: false,
            cta_summary: Default::default(),
            aligned_cta_summaries: BTreeMap::new(),
            aligned_strategy_summaries: BTreeMap::new(),
        })
    }

    /// Read-only settlement diagnostics, using the exact validated NAV fill stream.
    pub fn funding_boundary_fills(
        &self,
        source_id: &str,
        allocation: bool,
        symbol: &str,
        ts_us: i64,
    ) -> Vec<serde_json::Value> {
        let Some(source) = self.sources.get(&(source_id.to_owned(), allocation)) else {
            return Vec::new();
        };
        let fills = &source.prepared.fill_events;
        let start = fill_partition_point(fills, |f| f.fill_ts_us() < ts_us - 300_000_000);
        let end = fill_partition_point(fills, |f| f.fill_ts_us() <= ts_us + 300_000_000);
        (start..end)
            .filter_map(|i| {
                let fill = &fills[i];
                let e = &fill.event;
                (matches!(e.venue_code, 1 | 3) && e.symbol.as_str() == symbol).then(|| serde_json::json!({
                    "fill_ts_us": fill.fill_ts_us(),
                    "receive_ts_us": e.event_ts_us,
                    "signed_qty": if fill.side == Side::Buy { e.amount_update } else { -e.amount_update },
                    "price": e.price,
                    "record_key": e.record_key(),
                    "client_order_id": e.client_order_id,
                    "strategy": (!e.from_key_text.text().starts_with("paced_exec:")).then(||strategy_from_from_key(&e.from_key_text.text())),
                    "allocations": paced::paced_allocations(&e.from_key_text.text(),e.amount_update).ok().flatten(),
                    "internal_cross": e.order_type_code == INTERNAL_CROSS_ORDER_TYPE_CODE,
                }))
            })
            .collect()
    }

    pub fn funding_symbols(&self, report: &NavTimelineReport, allocation: bool) -> Vec<String> {
        let mut symbols = BTreeSet::new();
        for source_id in &report.selected_source_ids {
            let Some(source) = self.sources.get(&(source_id.clone(), allocation)) else {
                continue;
            };
            for ((symbol, venue), _) in &source.prepared.initial_states {
                if matches!(*venue, 1 | 3)
                    && supported_symbol(symbol)
                    && report.selected_symbols.contains(symbol)
                {
                    if let Ok(key) = crate::market_data::cache_symbol(symbol, *venue) {
                        symbols.insert(key);
                    }
                }
            }
            for symbol in &source.report.symbols {
                if supported_symbol(&symbol.symbol)
                    && report.selected_symbols.contains(&symbol.symbol)
                    && symbol.venues.iter().any(|v| matches!(v.venue_code, 1 | 3))
                {
                    for v in &symbol.venues {
                        if matches!(v.venue_code, 1 | 3) {
                            symbols.insert(
                                crate::market_data::cache_symbol(&symbol.symbol, v.venue_code)
                                    .expect("supported funding venue"),
                            );
                        }
                    }
                }
            }
            // Offset strategy inventories can exist even when account net quantity is zero.
            for ((_, symbol, venue), _) in &source.prepared.initial_strategy_states {
                if matches!(*venue, 1 | 3)
                    && supported_symbol(symbol)
                    && report.selected_symbols.contains(symbol)
                {
                    if let Ok(key) = crate::market_data::cache_symbol(symbol, *venue) {
                        symbols.insert(key);
                    }
                }
            }
            for fill in &source.prepared.fill_events {
                if fill.fill_ts_us() > report.end_ts_us {
                    break;
                }
                if matches!(fill.event.venue_code, 1 | 3)
                    && supported_symbol(&fill.event.symbol)
                    && report
                        .selected_symbols
                        .iter()
                        .any(|s| s == fill.event.symbol.as_str())
                {
                    symbols.insert(
                        crate::market_data::cache_symbol(&fill.event.symbol, fill.event.venue_code)
                            .expect("supported funding venue"),
                    );
                }
            }
        }
        symbols.into_iter().collect()
    }

    pub fn estimate_funding_records(
        &self,
        report: &NavTimelineReport,
        allocation: bool,
        rates: &BTreeMap<String, Arc<Vec<FundingRate>>>,
    ) -> Result<FundingEstimateRecords> {
        let earliest = rates
            .values()
            .flat_map(|v| v.iter())
            .map(|r| r.estimate_ts_us())
            .filter(|ts| *ts >= report.start_ts_us && *ts <= report.end_ts_us)
            .min();
        if let Some(earliest) = earliest {
            // Settlement diagnostics count fills on both sides of the boundary.
            if self.needs_history(&report.selected_source_ids, Some(earliest)) {
                let _budget = daily::replay_lock();
                return self
                    .restore_window_with_lookback(
                        &report.selected_source_ids,
                        Some(earliest),
                        report.end_ts_us.saturating_add(BOUNDARY_US),
                        allocation,
                        BOUNDARY_US,
                    )?
                    .estimate_funding_records(report, allocation, rates);
            }
        }
        let mut settlements: Vec<_> = rates
            .values()
            .flat_map(|rows| rows.iter())
            .map(|r| (r.estimate_ts_us(), r))
            .filter(|(ts, r)| {
                *ts >= report.start_ts_us
                    && *ts <= report.end_ts_us
                    && report.selected_symbols.contains(&r.symbol)
            })
            .collect();
        settlements.sort_by(|a, b| {
            (a.0, &a.1.symbol, &a.1.rate_type).cmp(&(b.0, &b.1.symbol, &b.1.rate_type))
        });
        let mut measured = FundingEstimateRecords::default();
        for source_id in &report.selected_source_ids {
            let source = self
                .sources
                .get(&(source_id.clone(), allocation))
                .context("funding NAV source unavailable")?;
            let config = self
                .config
                .sources
                .iter()
                .find(|s| &s.id == source_id)
                .context("funding source configuration unavailable")?;
            let venue = match config.venue.as_str() {
                "binance-futures" => 1,
                "okex-futures" => 3,
                _ => continue,
            };
            let settlements = settlements
                .iter()
                .copied()
                .filter(|(_, r)| r.venue_code == venue)
                .collect::<Vec<_>>();
            // A snapshot is an after-events anchor. Skip only settlements whose
            // pre-settlement holdings cannot be reconstructed, then initialize
            // at the first measurable settlement so opening lots are preserved.
            let measurable: Vec<_> = settlements
                .iter()
                .copied()
                .filter(|(ts, _)| {
                    source
                        .prepared
                        .snapshot_ts_us
                        .is_none_or(|anchor| anchor < *ts)
                })
                .collect();
            measured.skipped_settlements += settlements.len() - measurable.len();
            for (_, rate) in settlements.iter().filter(|(ts, _)| {
                source
                    .prepared
                    .snapshot_ts_us
                    .is_some_and(|anchor| anchor >= *ts)
            }) {
                *measured
                    .skipped_by_symbol
                    .entry(crate::market_data::cache_symbol(
                        &rate.symbol,
                        rate.venue_code,
                    )?)
                    .or_default() += 1;
            }
            let Some(first) = measurable.first() else {
                continue;
            };
            let checkpoint = source
                .checkpoints
                .iter()
                .rev()
                .find(|cp| cp.ts_us <= first.0);
            let (mut state, mut index) = match checkpoint {
                Some(cp) => (cp.state.clone(), cp.next_fill),
                None => (initial_timeline_state(config, &source.prepared)?, 0),
            };
            state.activate_snapshot_at(first.0);
            // Quantities alone are sufficient for funding; seed them from NAV's
            // immutable checkpoint, then apply the remaining validated fills once.
            let venue_code = venue;
            let mut quantities: BTreeMap<String, f64> = state
                .states
                .iter()
                .filter(|((_, venue), _)| *venue == venue_code)
                .map(|((symbol, _), s)| {
                    (
                        symbol.clone(),
                        s.fifo.long_quantity(1.0) - s.fifo.short_quantity(1.0),
                    )
                })
                .collect();
            let mut strategies: BTreeMap<(String, String), f64> = state
                .strategy_states
                .iter()
                .filter(|((_, _, venue), _)| *venue == venue_code)
                .map(|((strategy, symbol, _), s)| {
                    (
                        (strategy.clone(), symbol.clone()),
                        s.fifo.long_quantity(1.0) - s.fifo.short_quantity(1.0),
                    )
                })
                .collect();
            let fills = &source.prepared.fill_events;
            let mut allocation_index = state.next_allocation;
            let allocations = &source.prepared.allocations;
            for &(settlement_ts_us, rate) in &measurable {
                // The operator-selected estimate uses the scheduled hour.
                // At/after-boundary fills never move the estimated cutoff.
                while index < fills.len() && fills[index].fill_ts_us() < settlement_ts_us {
                    let fill = &fills[index];
                    apply_funding_allocations(
                        allocations,
                        &mut allocation_index,
                        fill.fill_ts_us(),
                        venue,
                        &mut strategies,
                    );
                    if fill.event.venue_code == venue {
                        let signed = match fill.side {
                            Side::Buy => fill.event.amount_update,
                            Side::Sell => -fill.event.amount_update,
                        };
                        *quantities
                            .entry(fill.event.symbol.as_str().to_owned())
                            .or_default() += signed;
                        for (strategy, qty) in fill.allocations()? {
                            if !(state.strategy_allocation_active
                                && is_system_position_close(&strategy))
                            {
                                *strategies
                                    .entry((strategy, fill.event.symbol.as_str().to_owned()))
                                    .or_default() += qty.copysign(signed);
                            }
                        }
                    }
                    index += 1;
                }
                apply_funding_allocations(
                    allocations,
                    &mut allocation_index,
                    settlement_ts_us,
                    venue,
                    &mut strategies,
                );
                let quantity = quantities.get(&rate.symbol).copied().unwrap_or(0.0);
                let Some(mark_price) = rate.mark_price else {
                    measured.skipped_settlements += 1;
                    *measured
                        .skipped_by_symbol
                        .entry(crate::market_data::cache_symbol(
                            &rate.symbol,
                            rate.venue_code,
                        )?)
                        .or_default() += 1;
                    continue;
                };
                let factor = -mark_price * rate.rate;
                let mut owners = BTreeMap::new();
                let mut allocated = 0.0;
                for ((strategy, symbol), qty) in &strategies {
                    if symbol == &rate.symbol {
                        allocated += qty;
                        *owners.entry(strategy.clone()).or_default() += qty * factor;
                    }
                }
                if state.strategy_allocation_active {
                    *owners.entry(UNALLOCATED_STRATEGY.to_string()).or_default() +=
                        (quantity - allocated) * factor;
                }
                let near_start = fill_partition_point(fills, |f| {
                    f.fill_ts_us() < settlement_ts_us.saturating_sub(BOUNDARY_US)
                });
                let near_end = fill_partition_point(fills, |f| {
                    f.fill_ts_us() <= settlement_ts_us.saturating_add(BOUNDARY_US)
                });
                let boundary_fill_count = (near_start..near_end)
                    .filter(|i| {
                        let event = &fills[*i].event;
                        event.venue_code == venue
                            && event.symbol.as_str() == rate.symbol
                            && event.order_type_code != INTERNAL_CROSS_ORDER_TYPE_CODE
                    })
                    .count();
                let income = quantity * factor;
                if !income.is_finite() || !owners.values().all(|v: &f64| v.is_finite()) {
                    measured.skipped_settlements += 1;
                    *measured
                        .skipped_by_symbol
                        .entry(crate::market_data::cache_symbol(
                            &rate.symbol,
                            rate.venue_code,
                        )?)
                        .or_default() += 1;
                    continue;
                }
                measured.records.push(FundingEstimateRecord {
                    venue_code: venue,
                    source_id: source_id.clone(),
                    symbol: rate.symbol.clone(),
                    asset: rate.symbol[rate.symbol.len() - 4..].to_string(),
                    ts_us: settlement_ts_us,
                    rate_type: rate.rate_type.clone(),
                    rate: rate.rate,
                    mark_price,
                    quantity,
                    income_quote: income,
                    strategies: owners,
                    boundary_fill_count,
                });
            }
        }
        measured.records.sort_by(|a, b| {
            (a.ts_us, &a.source_id, &a.symbol, &a.rate_type).cmp(&(
                b.ts_us,
                &b.source_id,
                &b.symbol,
                &b.rate_type,
            ))
        });
        Ok(measured)
    }
}

fn apply_funding_allocations(
    snapshots: &[allocation::AllocationSnapshot],
    index: &mut usize,
    before_us: i64,
    venue: i16,
    strategies: &mut BTreeMap<(String, String), f64>,
) {
    while let Some(snapshot) = snapshots.get(*index) {
        if snapshot.snapshot_ts_us >= before_us {
            break;
        }
        for p in &snapshot.positions {
            if p.venue_code == venue && p.strategy != UNALLOCATED_STRATEGY {
                strategies.insert((p.strategy.clone(), p.symbol.clone()), p.after_qty);
            }
        }
        *index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::StrategySnapshotPosition;

    const OFFSET: i64 = 3_400_000_000;

    #[test]
    fn residual_correction_is_derived_once_and_applies_after_equal_time_fills() {
        let positions = [("alpha", 2.0, 0.0), (UNALLOCATED_STRATEGY, -2.0, 0.0)]
            .into_iter()
            .map(
                |(strategy, before_qty, after_qty)| allocation::AllocationPosition {
                    strategy: strategy.into(),
                    symbol: "BTCUSDT".into(),
                    venue_code: 1,
                    before_qty,
                    after_qty,
                    reference_price: 100.0,
                },
            )
            .collect();
        let corrections = vec![allocation::AllocationSnapshot {
            source_id: "alignment".into(),
            snapshot_ts_us: 100,
            positions,
            restatements: Vec::new(),
        }];
        let mut owners = BTreeMap::from([(("alpha".into(), "BTCUSDT".into()), 2.0)]);
        let mut index = 0;
        apply_funding_allocations(&corrections, &mut index, 100, 1, &mut owners);
        assert_eq!(owners[&("alpha".into(), "BTCUSDT".into())], 2.0);
        apply_funding_allocations(&corrections, &mut index, 101, 1, &mut owners);
        assert_eq!(owners[&("alpha".into(), "BTCUSDT".into())], 0.0);
        assert!(!owners.keys().any(|(s, _)| s == UNALLOCATED_STRATEGY));
        owners.insert(("alpha".into(), "BTCUSDT".into()), 1.0);
        apply_funding_allocations(&corrections, &mut index, 200, 1, &mut owners);
        assert_eq!(owners[&("alpha".into(), "BTCUSDT".into())], 1.0);
    }

    fn fixture() -> (NavTimelineCache, NavTimelineReport) {
        fixture_for_venue(1)
    }
    fn fixture_for_venue(perp_venue: i16) -> (NavTimelineCache, NavTimelineReport) {
        let mut config: AppConfig =
            toml::from_str(include_str!("../../config/cta-manager.example.toml")).unwrap();
        config.sources.truncate(1);
        let source = &mut config.sources[0];
        source.id = "funding-fixture".into();
        source.enabled = true;
        source.venue = if perp_venue == 3 {
            "okex-futures"
        } else {
            "binance-futures"
        }
        .into();
        source.maker_fee_rate = Some(0.0);
        source.taker_fee_rate = Some(0.0);
        let id = source.id.clone();
        let position = |strategy: &str, symbol: &str, venue, quantity| StrategySnapshotPosition {
            strategy_name: strategy.into(),
            symbol: symbol.into(),
            venue_code: venue,
            quantity,
            reference_price: 100.0,
        };
        let strategy = StrategyPositionSnapshot {
            opening_restatement: None,
            source_id: id.clone(),
            snapshot_ts_us: OFFSET + 100_000_000,
            positions: vec![
                position("alpha", "BTCUSDT", perp_venue, 3.0),
                position("beta", "BTCUSDT", perp_venue, -1.0),
                position("alpha", "BTCUSDC", perp_venue, -4.0),
                position("alpha", "BTC", perp_venue - 1, 100.0),
            ],
        };
        let snapshot = strategy.account_snapshot().unwrap();
        let event = |ts, side, qty, owner: &str, kind| {
            let ts = OFFSET + ts;
            Arc::<NavEvent>::new(
                NavEventFields {
                    record_key: format!("{ts}-{owner}").into(),
                    event_ts_us: ts,
                    create_ts_us: ts,
                    update_ts_us: ts,
                    signal_ts_us: ts,
                    symbol: "BTCUSDT".into(),
                    client_order_id: ts,
                    venue_code: perp_venue,
                    venue: crate::model::venue_name(perp_venue as u8).into(),
                    order_type_code: kind,
                    side_code: side,
                    price: 100.0,
                    amount_update: qty,
                    from_key_text: format!("batch_exec:{owner}").into(),
                    fill_liquidity: None,
                    report_liquidity: None,
                }
                .into(),
            )
        };
        let history = NavSourceHistory {
            events: vec![
                event(150_000_000, 1, 1.0, "alpha", 1),
                event(170_000_000, 1, 1.0, "alpha", INTERNAL_CROSS_ORDER_TYPE_CODE),
                event(170_000_000, 2, 1.0, "beta", INTERNAL_CROSS_ORDER_TYPE_CODE),
                event(180_000_000, 2, 1.0, "SYSTEM_POSITION_CLOSE", 1),
                event(200_000_000, 1, 10.0, "alpha", 1),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let cache = NavTimelineCache::build(
            config,
            Arc::new(BTreeMap::from([(id.clone(), snapshot)])),
            Arc::new(BTreeMap::from([(id.clone(), strategy)])),
            Arc::new(BTreeMap::from([(id.clone(), history)])),
        )
        .unwrap();
        let report = cache
            .rebuild(
                NavTimelineRequest {
                    start_ts_us: Some(OFFSET + 190_000_000),
                    end_ts_us: OFFSET + 210_000_000,
                    selected_source_ids: vec![id],
                    selected_symbols: Vec::new(),
                    max_points: 1000,
                    tick_interval_us: None,
                },
                true,
            )
            .unwrap();
        (cache, report.as_ref().clone())
    }

    #[test]
    fn okex_funding_uses_its_own_inventory_rates_and_strategy_ownership() {
        let (cache, report) = fixture_for_venue(3);
        assert_eq!(
            cache.funding_symbols(&report, true),
            vec!["okex-futures:BTCUSDC", "okex-futures:BTCUSDT"]
        );
        let okx = FundingRate {
            venue_code: 3,
            symbol: "BTCUSDT".into(),
            ts_us: OFFSET + 200_000_000,
            rate: 0.001,
            mark_price: Some(200.0),
            rate_type: "OKX_closed_1m_mark_estimate".into(),
        };
        let bn = FundingRate {
            venue_code: 1,
            rate: 0.9,
            ..okx.clone()
        };
        let rates = BTreeMap::from([
            ("okex-futures:BTCUSDT".into(), Arc::new(vec![okx])),
            ("BTCUSDT".into(), Arc::new(vec![bn])),
        ]);
        let measured = cache
            .estimate_funding_records(&report, true, &rates)
            .unwrap();
        assert_eq!(measured.records.len(), 1);
        let r = &measured.records[0];
        assert_eq!(r.venue_code, 3);
        assert_eq!(r.quantity, 2.0);
        assert!((r.income_quote + 0.4).abs() < 1e-12);
        assert!((r.strategies.values().sum::<f64>() - r.income_quote).abs() < 1e-12);
        let mut partial = rates.clone();
        let mut rows = partial["okex-futures:BTCUSDT"].as_ref().clone();
        rows.push(FundingRate {
            ts_us: OFFSET + 210_000_000,
            mark_price: None,
            ..rows[0].clone()
        });
        partial.insert("okex-futures:BTCUSDT".into(), Arc::new(rows));
        let measured = cache
            .estimate_funding_records(&report, true, &partial)
            .unwrap();
        assert_eq!(measured.skipped_settlements, 1);
        let view = crate::funding_rates::RateCoverage {
            rates: partial,
            ..Default::default()
        };
        let estimate = crate::funding_rates::estimate_timeline(&report, &view, &measured);
        assert_eq!(estimate.income_quote, Some(-0.4));
        assert!(estimate.unavailable_reason.is_some());
    }

    #[test]
    fn estimates_signed_strategy_inventory_residual_and_usdc_without_spot_contamination() {
        let (cache, report) = fixture();
        let symbols = cache.funding_symbols(&report, true);
        assert_eq!(symbols, vec!["BTCUSDC", "BTCUSDT"]);
        let rate = |symbol: &str, rate, mark| FundingRate {
            venue_code: 1,
            symbol: symbol.into(),
            ts_us: OFFSET + 200_000_000,
            rate,
            mark_price: Some(mark),
            rate_type: "Regular".into(),
        };
        let rates = BTreeMap::from([
            (
                "BTCUSDT".into(),
                Arc::new(vec![rate("BTCUSDT", 0.001, 100.0)]),
            ),
            (
                "BTCUSDC".into(),
                Arc::new(vec![rate("BTCUSDC", -0.002, 200.0)]),
            ),
        ]);
        let records = cache
            .estimate_funding_records(&report, true, &rates)
            .unwrap();
        let usdt = records
            .records
            .iter()
            .find(|r| r.symbol == "BTCUSDT")
            .unwrap();
        assert_eq!(usdt.quantity, 2.0); // Equal-timestamp buy is excluded.
        assert!((usdt.income_quote + 0.2).abs() < 1e-12);
        assert!((usdt.strategies["alpha"] + 0.5).abs() < 1e-12);
        assert!((usdt.strategies["beta"] - 0.2).abs() < 1e-12);
        assert!((usdt.strategies["__unallocated__"] - 0.1).abs() < 1e-12);
        assert_eq!(usdt.boundary_fill_count, 1);
        let usdc = records
            .records
            .iter()
            .find(|r| r.symbol == "BTCUSDC")
            .unwrap();
        assert_eq!(usdc.asset, "USDC");
        assert!((usdc.income_quote + 1.6).abs() < 1e-12);
        for record in &records.records {
            assert!((record.strategies.values().sum::<f64>() - record.income_quote).abs() < 1e-12);
        }
        let coverage = crate::funding_rates::RateCoverage {
            rates,
            ..Default::default()
        };
        let estimate = crate::funding_rates::estimate_timeline(&report, &coverage, &records);
        assert!((estimate.income_quote.unwrap() + 1.8).abs() < 1e-12);
        assert!(
            (estimate
                .strategies
                .iter()
                .map(|s| s.income_quote)
                .sum::<f64>()
                + 1.8)
                .abs()
                < 1e-12
        );
        let mut filtered = report.clone();
        filtered.selected_symbols = vec!["BTCUSDC".into()];
        let selected = cache
            .estimate_funding_records(&filtered, true, &coverage.rates)
            .unwrap();
        assert_eq!(selected.records.len(), 1);
    }

    #[test]
    fn shanghai_daily_fees_add_to_full_window_and_late_fills_invalidate_only_later_days() {
        use crate::funding_daily::{DAY_US, day_start};
        let (cache, mut report) = fixture();
        let first_day = day_start(report.start_ts_us);
        report.end_ts_us = first_day + 3 * DAY_US - 1;
        let cutoffs = (1..=3)
            .map(|i| first_day + i * DAY_US - 1)
            .collect::<Vec<_>>();
        let rates = BTreeMap::from([(
            "BTCUSDT".into(),
            Arc::new(
                [
                    OFFSET + 200_000_000,
                    first_day + DAY_US,
                    first_day + 2 * DAY_US,
                ]
                .into_iter()
                .map(|ts_us| FundingRate {
                    venue_code: 1,
                    symbol: "BTCUSDT".into(),
                    ts_us,
                    rate: 0.001,
                    mark_price: Some(100.0),
                    rate_type: "Special".into(),
                })
                .collect(),
            ),
        )]);
        let full = cache
            .estimate_funding_records(&report, true, &rates)
            .unwrap();
        let mut daily = Vec::new();
        for (i, end) in cutoffs.iter().enumerate() {
            let mut day = report.clone();
            day.start_ts_us = report.start_ts_us.max(first_day + i as i64 * DAY_US);
            day.end_ts_us = *end;
            daily.extend(
                cache
                    .estimate_funding_records(&day, true, &rates)
                    .unwrap()
                    .records,
            );
        }
        assert_eq!(full.records.len(), 3);
        assert_eq!(daily.len(), full.records.len());
        let amount =
            |rows: &[FundingEstimateRecord]| rows.iter().map(|r| r.income_quote).sum::<f64>();
        assert!((amount(&daily) - amount(&full.records)).abs() < 1e-12);
        assert!((amount(&daily) + 2.6).abs() < 1e-12);

        let id = &report.selected_source_ids[0];
        let original = cache.funding_daily_fingerprints(id, &cutoffs).unwrap();
        let mut histories = cache.histories.as_ref().clone();
        let history = histories.get_mut(id).unwrap();
        let mut late = history.events[0].as_ref().clone();
        late.event_ts_us = first_day + DAY_US + 1;
        late.set_record_key("late-second-day".into());
        late.update_ts_us = late.event_ts_us;
        late.create_ts_us = late.event_ts_us;
        late.client_order_id = late.event_ts_us;
        history.events.push_back(Arc::new(late));
        let amended = NavTimelineCache::build(
            cache.config.clone(),
            cache.snapshots.clone(),
            cache.strategy_snapshots.clone(),
            Arc::new(histories),
        )
        .unwrap();
        let changed = amended.funding_daily_fingerprints(id, &cutoffs).unwrap();
        assert_eq!(original[&cutoffs[0]], changed[&cutoffs[0]]);
        assert_ne!(original[&cutoffs[1]], changed[&cutoffs[1]]);
        assert_ne!(original[&cutoffs[2]], changed[&cutoffs[2]]);
    }

    #[test]
    fn partial_funding_keeps_known_income_and_never_replaces_absent_coverage_with_zero() {
        let (cache, report) = fixture();
        let coverage = crate::funding_rates::RateCoverage {
            rates: BTreeMap::from([(
                "BTCUSDT".into(),
                Arc::new(vec![FundingRate {
                    venue_code: 1,
                    symbol: "BTCUSDT".into(),
                    ts_us: OFFSET + 200_000_000,
                    rate: 0.001,
                    mark_price: Some(100.0),
                    rate_type: "Regular".into(),
                }]),
            )]),
            unavailable_reason: Some("仅部分时段及币种有公开费率".into()),
            ..Default::default()
        };
        let records = cache
            .estimate_funding_records(&report, true, &coverage.rates)
            .unwrap();
        let estimate = crate::funding_rates::estimate_timeline(&report, &coverage, &records);
        assert!((estimate.income_quote.unwrap() + 0.2).abs() < 1e-12);
        assert_eq!(estimate.settlement_count, 1);
        assert!(estimate.unavailable_reason.is_some());
        assert_eq!(estimate.points.first().unwrap().funding_income_quote, 0.0);
        assert_eq!(
            estimate.points.last().unwrap().funding_income_quote,
            estimate.income_quote.unwrap()
        );
        assert!(
            (estimate
                .strategies
                .iter()
                .map(|s| s.income_quote)
                .sum::<f64>()
                + 0.2)
                .abs()
                < 1e-12
        );
        let absent = crate::funding_rates::RateCoverage {
            rates: BTreeMap::new(),
            ..coverage
        };
        let estimate =
            crate::funding_rates::estimate_timeline(&report, &absent, &Default::default());
        assert_eq!(estimate.income_quote, None);
        assert!(estimate.points.is_empty());
        assert!(estimate.strategies.is_empty());
    }

    #[test]
    fn unmeasurable_settlements_are_excluded_without_losing_known_income() {
        let (cache, mut report) = fixture();
        let anchor = OFFSET + 100_000_000;
        report.start_ts_us = anchor - 1;
        let rate = |ts_us, rate| FundingRate {
            venue_code: 1,
            symbol: "BTCUSDT".into(),
            ts_us,
            rate,
            mark_price: Some(100.0),
            rate_type: "Special".into(),
        };
        let coverage = crate::funding_rates::RateCoverage {
            rates: BTreeMap::from([(
                "BTCUSDT".into(),
                Arc::new(vec![
                    rate(anchor - 1, 0.001),
                    rate(anchor, 0.001),
                    rate(OFFSET + 200_000_000, 0.001),
                    rate(OFFSET + 201_000_000, f64::MAX),
                ]),
            )]),
            ..Default::default()
        };
        for allocation in [false, true] {
            let measured = cache
                .estimate_funding_records(&report, allocation, &coverage.rates)
                .unwrap();
            assert_eq!(measured.skipped_settlements, 3);
            assert_eq!(measured.records.len(), 1);
            assert_eq!(measured.records[0].quantity, 2.0);
            let estimate = crate::funding_rates::estimate_timeline(&report, &coverage, &measured);
            assert_eq!(estimate.settlement_count, 1);
            assert!((estimate.income_quote.unwrap() + 0.2).abs() < 1e-12);
            assert!(estimate.unavailable_reason.unwrap().contains("3 次结算"));
            assert_eq!(
                estimate.points.last().unwrap().funding_income_quote,
                estimate.income_quote.unwrap()
            );
        }
        report.end_ts_us = anchor;
        let measured = cache
            .estimate_funding_records(&report, true, &coverage.rates)
            .unwrap();
        assert_eq!(measured.skipped_settlements, 2);
        let estimate = crate::funding_rates::estimate_timeline(&report, &coverage, &measured);
        assert_eq!(estimate.income_quote, None);
        assert_eq!(estimate.total_nav_after_fee_quote, None);
        assert!(estimate.points.is_empty());
    }

    #[test]
    fn regular_funding_uses_the_hour_even_when_published_milliseconds_later() {
        let (cache, mut report) = fixture();
        let hour = OFFSET + 200_000_000;
        report.end_ts_us = hour;
        let rate = FundingRate {
            venue_code: 1,
            symbol: "BTCUSDT".into(),
            ts_us: hour + 6_000,
            rate: 0.001,
            mark_price: Some(100.0),
            rate_type: "Regular".into(),
        };
        let rates = BTreeMap::from([("BTCUSDT".into(), Arc::new(vec![rate.clone()]))]);
        let records = cache
            .estimate_funding_records(&report, true, &rates)
            .unwrap();
        assert_eq!(records.records.len(), 1); // Included in a window ending exactly at the hour.
        assert_eq!(records.records[0].ts_us, hour);
        assert_eq!(records.records[0].quantity, 2.0); // At-hour buy of 10 is excluded.
        assert_eq!(records.records[0].boundary_fill_count, 1);
        let special = FundingRate {
            rate_type: "Special".into(),
            ..rate
        };
        assert_eq!(special.estimate_ts_us(), hour + 6_000);
    }

    #[test]
    fn account_snapshot_keeps_initial_owner_and_sources_do_not_mix() {
        let (cache, mut report) = fixture();
        let rates = BTreeMap::from([(
            "BTCUSDT".into(),
            Arc::new(vec![FundingRate {
                venue_code: 1,
                symbol: "BTCUSDT".into(),
                ts_us: OFFSET + 200_000_000,
                rate: 0.001,
                mark_price: Some(100.0),
                rate_type: "Regular".into(),
            }]),
        )]);
        let records = cache
            .estimate_funding_records(&report, false, &rates)
            .unwrap();
        assert!((records.records[0].strategies["__initial_position__"] + 0.1).abs() < 1e-12);
        assert!(
            !records.records[0]
                .strategies
                .contains_key("SYSTEM_POSITION_CLOSE")
        );
        assert!((records.records[0].income_quote + 0.2).abs() < 1e-12);
        report.selected_source_ids = vec!["another-account".into()];
        assert!(
            cache
                .estimate_funding_records(&report, false, &rates)
                .is_err()
        );
    }
}

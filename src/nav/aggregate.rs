//! Five-minute, per-market execution deltas for the factual NAV timeline.
//! A VWAP cannot encode a partial FIFO close. Store the exact closing inventory
//! alongside directional totals and require the identical opening FIFO.
use super::*;
use crate::agg_trade::{AggTrade, BUCKET_US, Slot};
use crate::manager_db::ManagerDb;
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize)]
struct SideTrades {
    total: AggTrade,
    maker: AggTrade,
    taker: AggTrade,
    unknown: AggTrade,
    internal: AggTrade,
}

impl SideTrades {
    fn add(&mut self, role: LiquidityRole, qty: f64, price: f64, rate: f64) {
        self.total.add(qty, price, rate);
        let component = match role {
            LiquidityRole::Maker => &mut self.maker,
            LiquidityRole::Taker => &mut self.taker,
            LiquidityRole::Unknown => &mut self.unknown,
            LiquidityRole::InternalCross => &mut self.internal,
        };
        component.add(qty, price, rate);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Trades {
    sides: [SideTrades; 2],
    opening: [u8; 32],
    closing: VenueState,
}

type Key = (String, i16, Option<String>);
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Bucket {
    source_id: String,
    open_ts_us: i64,
    rows: BTreeMap<Key, Trades>,
}

fn fingerprint(state: Option<&VenueState>) -> Option<[u8; 32]> {
    if state.is_some_and(|s| s.fifo.longs.len() + s.fifo.shorts.len() > 512) {
        return None;
    }
    Some(Sha256::digest(rmp_serde::to_vec(&state).ok()?).into())
}

impl TimelineSourceState {
    fn prior(&self, (symbol, venue, owner): &Key) -> Option<&VenueState> {
        match owner {
            Some(name) => self
                .strategy_states
                .get(&(name.clone(), symbol.clone(), *venue)),
            None => self.states.get(&(symbol.clone(), *venue)),
        }
    }

    fn project(&self, batch: &[&PreparedFill]) -> Result<Option<Bucket>> {
        let mut rows = BTreeMap::new();
        for &f in batch {
            let e = &f.event;
            let (maker, taker) = self.fee_rates.for_symbol(&e.symbol);
            let rate = match f.liquidity {
                LiquidityRole::Maker => maker,
                LiquidityRole::Taker | LiquidityRole::Unknown => taker,
                LiquidityRole::InternalCross => 0.,
            };
            let owners = f
                .allocations()?
                .filter(|(s, _)| !self.strategy_allocation_active || !is_system_position_close(s))
                .map(|(name, q)| (Some(name), q));
            for (owner, qty) in std::iter::once((None, e.amount_update)).chain(owners) {
                let key = (e.symbol.to_string(), e.venue_code, owner);
                let row = match rows.entry(key) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let prior = self.prior(entry.key());
                        let Some(opening) = fingerprint(prior) else {
                            return Ok(None);
                        };
                        entry.insert(Trades {
                            sides: Default::default(),
                            opening,
                            closing: prior.cloned().unwrap_or_else(|| VenueState::new(e)),
                        })
                    }
                };
                row.sides[usize::from(f.side == Side::Sell)].add(f.liquidity, qty, e.price, rate);
                row.closing.apply_fill(
                    e,
                    qty,
                    f.side,
                    &self.fee_rates,
                    f.liquidity,
                    f.fill_ts_us(),
                )?;
            }
            if rows.len() > 64 {
                return Ok(None);
            }
        }
        Ok(Some(Bucket {
            source_id: self.source_id.clone(),
            open_ts_us: batch[0].fill_ts_us().div_euclid(BUCKET_US) * BUCKET_US,
            rows,
        }))
    }

    fn bucket_slot<'a>(&self, batch: &[&PreparedFill], db: &'a ManagerDb) -> Slot<'a> {
        let mut hash = Sha256::new();
        hash.update(b"factual-5m-v3");
        hash.update(self.source_id.as_bytes());
        hash.update([0, self.strategy_allocation_active as u8]);
        for f in batch {
            let e = &f.event;
            for s in [
                e.symbol.as_str(),
                e.venue.as_str(),
                e.from_key_text.as_str(),
            ] {
                hash.update((s.len() as u64).to_be_bytes());
                hash.update(s.as_bytes());
            }
            let (maker, taker) = self.fee_rates.for_symbol(&e.symbol);
            hash.update(maker.to_be_bytes());
            hash.update(taker.to_be_bytes());
            hash.update(f.fill_ts_us().to_be_bytes());
            hash.update(e.venue_code.to_be_bytes());
            hash.update(e.price.to_be_bytes());
            hash.update(e.amount_update.to_be_bytes());
            hash.update([
                f.side as u8,
                f.liquidity as u8,
                f.initial_position_close as u8,
            ]);
        }
        Slot::new(db, hash)
    }

    fn can_project(&self, batch: &[&PreparedFill], last: i64) -> bool {
        // All fills stamped at the correction time precede that correction.
        batch.len() >= 24
            && self
                .allocations
                .get(self.next_allocation)
                .is_none_or(|a| a.snapshot_ts_us >= last)
            && batch.iter().all(|f| matches!(f.event.venue_code, 0..=3))
    }

    pub(super) fn apply_bucket(&mut self, batch: &[&PreparedFill], db: &ManagerDb) -> Result<()> {
        let first = batch[0].fill_ts_us();
        let last = batch.last().unwrap().fill_ts_us();
        self.advance_allocations(first, false)?;
        self.activate_snapshot_at(first);
        if !self.can_project(batch, last) {
            for f in batch {
                self.apply_fill(f)?;
            }
            return Ok(());
        }
        let slot = self.bucket_slot(batch, db);
        let bucket = if let Some(rows) = slot.read::<Bucket>()
            && rows.source_id == self.source_id
            && rows
                .rows
                .iter()
                .all(|(key, row)| fingerprint(self.prior(key)) == Some(row.opening))
        {
            rows
        } else if let Some(rows) = self.project(batch)? {
            slot.save(&rows);
            rows
        } else {
            for f in batch {
                self.apply_fill(f)?;
            }
            return Ok(());
        };
        self.apply_closing(bucket);
        Ok(())
    }

    pub(super) fn apply_closing(&mut self, bucket: Bucket) {
        for ((symbol, venue, owner), row) in bucket.rows {
            if let Some(owner) = owner {
                self.strategy_states
                    .insert((owner, symbol, venue), row.closing);
            } else {
                self.latest_marks
                    .insert((symbol.clone(), venue), row.closing.latest_fill_price);
                self.states.insert((symbol, venue), row.closing);
            }
        }
    }
}

// A contiguous prefix of an old timeline, replayed before the hot fills.
// Calibration boundaries and exceptional executions keep their original order.
#[derive(Debug, Serialize, Deserialize)]
pub(super) enum ColdEvent {
    Fill(PreparedFill),
    Closing(i64, Bucket),
}

pub(super) fn compress(
    db: &ManagerDb,
    mut state: TimelineSourceState,
    fills: &im::Vector<PreparedFill>,
    window: std::ops::Range<i64>,
    ends: &[i64],
) -> Result<Option<Vec<ColdEvent>>> {
    let id = state.source_id.clone();
    let source = TimelineSourceEvents {
        id: &id,
        snapshot: None,
        fills: fills.clone(),
        aggregate: Some(db),
        window,
        ends,
        cold: &[],
    };
    // Bound the additional live state while the original history is still
    // referenced. Very sparse or fragmented spans use normal replay.
    let mut result = Vec::new();
    let mut weight = 0usize;
    for event in source.events(0) {
        match event {
            TimelineEvent::Fill { fill, .. } => {
                state.apply_fill(fill)?;
                result.push(ColdEvent::Fill(fill.clone()));
                weight += 1;
            }
            TimelineEvent::Bucket { batch, .. } => {
                let first = batch[0].fill_ts_us();
                let last = batch.last().unwrap().fill_ts_us();
                state.advance_allocations(first, false)?;
                state.activate_snapshot_at(first);
                if state.can_project(&batch, last)
                    && let Some(bucket) = state.project(&batch)?
                {
                    weight += bucket
                        .rows
                        .values()
                        .map(|r| {
                            let fifo = &r.closing.fifo;
                            4 + (fifo.longs.len() + fifo.shorts.len()).div_ceil(8)
                        })
                        .sum::<usize>();
                    state.apply_closing(bucket.clone());
                    result.push(ColdEvent::Closing(first, bucket));
                } else {
                    weight += batch.len();
                    for fill in batch {
                        state.apply_fill(fill)?;
                        result.push(ColdEvent::Fill(fill.clone()));
                    }
                }
            }
            _ => unreachable!("cold input has no previous projections or snapshot event"),
        }
        if weight > 100_000 {
            return Ok(None);
        }
    }
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kline::MINUTE_US as M;
    use crate::nav::tests::{app_config, event_at, source_at};

    fn fixture(minutes: i64, count: i64) -> NavTimelineCache {
        let mut source = source_at("a", std::path::Path::new("/unused"), 0.);
        source.maker_fee_rate = Some(-0.0001);
        source.taker_fee_rate = Some(0.001);
        let mut history = NavSourceHistory::default();
        for minute in 1..=minutes {
            for i in 1..=count {
                let t = minute * M + i;
                let mut e = event_at(
                    t,
                    t,
                    "BTCUSDT",
                    1,
                    if i % 4 < 2 { 1 } else { 2 },
                    101. + ((i - 1) % 12) as f64,
                    if i % 2 == 0 { 2. } else { 1. },
                );
                e.from_key_text =
                    r#"paced_exec:[["batch_exec:alpha",123,20,8],["batch_exec:beta",125,10,4]]"#
                        .into();
                e.fill_liquidity = Some(if i % 2 == 0 {
                    crate::model::FillLiquidity::Maker
                } else {
                    crate::model::FillLiquidity::Taker
                });
                history.events.push_back(e.into());
            }
        }
        NavTimelineCache::build(
            app_config(vec![source]),
            Arc::default(),
            Arc::default(),
            Arc::new(BTreeMap::from([("a".into(), history)])),
        )
        .unwrap()
    }

    fn report(cache: &NavTimelineCache, end: i64) -> NavTimelineReport {
        cache
            .compute_timeline(
                NavTimelineRequest {
                    start_ts_us: Some(M),
                    end_ts_us: end,
                    selected_source_ids: vec!["a".into()],
                    selected_symbols: vec![],
                    max_points: 3500,
                    tick_interval_us: Some(BUCKET_US),
                },
                false,
                None,
                false,
                None,
            )
            .unwrap()
    }

    #[test]
    fn agg_trade_preserves_paced_legs_fees_reversals_and_partial_buckets() {
        let dir = tempfile::tempdir().unwrap();
        let db = ManagerDb::open(dir.path()).unwrap();
        let mut cache = fixture(9, 24);
        let raw = report(&cache, 10 * M);
        let partial = report(&cache, 7 * M + 9);
        cache.aggregate_store = Some(Arc::new(daily::DailyFifoStore::open(db.clone()).unwrap()));
        assert_eq!(report(&cache, 10 * M), raw);
        let p = &cache.sources[&("a".to_string(), false)].prepared;
        let mut state = initial_timeline_state(&cache.config.sources[0], p).unwrap();
        let batch = p
            .fill_events
            .iter()
            .skip(4 * 24)
            .take(5 * 24)
            .collect::<Vec<_>>();
        let slot = state.bucket_slot(&batch, &db);
        assert!(slot.read::<Bucket>().is_none());
        cache.config.dashboard.agg_trade_sources.insert("a".into());
        assert_eq!(report(&cache, 10 * M), raw);
        assert_eq!(report(&cache, 10 * M), raw);
        assert_eq!(report(&cache, 7 * M + 9), partial);
        let bucket = slot.read::<Bucket>().unwrap();
        assert_eq!(bucket.open_ts_us, 5 * M);
        assert!(
            state
                .bucket_slot(&p.fill_events.iter().take(4 * 24).collect::<Vec<_>>(), &db)
                .read::<Bucket>()
                .is_none()
        );
        let rows = bucket.rows;
        assert_eq!(rows.len(), 3);
        let [buy, sell] = rows[&("BTCUSDT".into(), 1, None)].sides;
        for side in [buy, sell] {
            assert_eq!((side.maker.count, side.maker.quantity), (30, 60.));
            assert_eq!((side.taker.count, side.taker.quantity), (30, 30.));
            assert_eq!(side.unknown.count + side.internal.count, 0);
            assert!(side.maker.fee < 0. && side.taker.fee > 0.);
            assert_eq!(
                side.maker.turnover + side.taker.turnover,
                side.total.turnover
            );
        }
        let (buy, sell) = (buy.total, sell.total);
        assert_eq!(
            (buy.count, sell.count, buy.quantity, sell.quantity),
            (60, 60, 90., 90.)
        );
        assert_eq!(
            buy.vwap,
            Some((101. + 108. * 2. + 105. + 104. * 2. + 109. + 112. * 2.) / 9.)
        );
        assert!(buy.fee > 0.);
        assert_eq!(
            rows[&("BTCUSDT".into(), 1, Some("alpha".into()))].sides[0]
                .total
                .quantity,
            60.
        );
        // An older late fill changes the opening, without changing this bucket's key.
        state.apply_fill(batch[0]).unwrap();
        let mut expected = state.clone();
        for f in &batch {
            expected.apply_fill(f).unwrap();
        }
        state.apply_bucket(&batch, &db).unwrap();
        assert_eq!(
            rmp_serde::to_vec(&state).unwrap(),
            rmp_serde::to_vec(&expected).unwrap()
        );
        state.fee_rates.taker += 0.001;
        assert!(state.bucket_slot(&batch, &db).read::<Bucket>().is_none());
    }

    #[test]
    fn agg_trade_correction_after_same_timestamp_fill_keeps_exact_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let db = ManagerDb::open(dir.path()).unwrap();
        let cache = fixture(14, 24);
        let p = &cache.sources[&("a".to_string(), false)].prepared;
        let mut state = initial_timeline_state(&cache.config.sources[0], p).unwrap();
        let cut = 7 * M + 1;
        // The first fill of each minute buys one unit. Prior minutes are flat.
        let leg = |name: &str, before_qty, after_qty| allocation::AllocationPosition {
            strategy: name.into(),
            symbol: "BTCUSDT".into(),
            venue_code: 1,
            before_qty,
            after_qty,
            reference_price: 102.,
        };
        state.allocations = Arc::new(vec![allocation::AllocationSnapshot {
            source_id: "a".into(),
            snapshot_ts_us: cut,
            positions: vec![leg("alpha", 2. / 3., 0.), leg("beta", 1. / 3., 1.)],
            restatements: Vec::new(),
        }]);
        let mut raw = state.clone();
        for fill in &p.fill_events {
            raw.apply_fill(fill).unwrap();
        }
        let events = compress(&db, state.clone(), &p.fill_events, 0..15 * M, &[])
            .unwrap()
            .unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e,ColdEvent::Fill(f) if f.fill_ts_us()==cut))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e,ColdEvent::Closing(t,_) if *t>cut))
        );
        for event in events {
            match event {
                ColdEvent::Fill(f) => state.apply_fill(&f).unwrap(),
                ColdEvent::Closing(t, b) => {
                    state.advance_allocations(t, false).unwrap();
                    state.apply_closing(b);
                }
            }
        }
        assert_eq!(state.next_allocation, 1);
        assert_eq!(
            rmp_serde::to_vec(&state).unwrap(),
            rmp_serde::to_vec(&raw).unwrap()
        );
    }

    #[test]
    #[ignore = "release performance probe"]
    fn agg_trade_cold_window_benchmark() {
        use crate::nav::tests::{strategy_event_at, write_events};
        let dir = tempfile::tempdir().unwrap();
        let exec = dir.path().join("exec");
        let db = ManagerDb::open(&dir.path().join("manager")).unwrap();
        let store = Arc::new(daily::DailyFifoStore::open(db).unwrap());
        let day = crate::funding_daily::DAY_US;
        let start = crate::funding_daily::day_start(1_790_000_000_000_000);
        let config = app_config(vec![source_at("a", &exec, -0.0002)]);
        let events = (0..28800)
            .map(|i| {
                let ts = start + (i / 100) * BUCKET_US + i % 100;
                strategy_event_at(
                    ts,
                    ts,
                    "BTCUSDT",
                    1,
                    if i % 4 < 2 { 1 } else { 2 },
                    100. + (i % 17) as f64,
                    1.,
                    if i % 2 == 0 { "alpha" } else { "beta" },
                )
            })
            .collect::<Vec<_>>();
        write_events(&exec, &events);
        let mut cache = NavTimelineCache::refresh_daily(
            config,
            Arc::default(),
            Arc::default(),
            &BTreeMap::new(),
            &mut NavHistoryStore::default(),
            None,
            store,
            start + 10 * day,
        )
        .unwrap();
        let request = NavTimelineRequest {
            selected_source_ids: vec!["a".into()],
            selected_symbols: vec![],
            start_ts_us: Some(start),
            end_ts_us: start + day,
            max_points: 800,
            tick_interval_us: Some(BUCKET_US),
        };
        let run = |c: &NavTimelineCache| {
            let timer = std::time::Instant::now();
            let report = c.rebuild(request.clone(), true).unwrap();
            (report, timer.elapsed())
        };
        let (raw, a) = run(&cache);
        cache.config.dashboard.agg_trade_sources.insert("a".into());
        let (first, b) = run(&cache);
        let (again, c) = run(&cache);
        assert_eq!(raw, first);
        assert_eq!(raw, again);
        eprintln!("historical 28800 fills raw={a:?} populate={b:?} cached={c:?}");
    }

    #[test]
    #[ignore = "release performance probe"]
    fn agg_trade_benchmark() {
        let dir = tempfile::tempdir().unwrap();
        let db = ManagerDb::open(dir.path()).unwrap();
        for count in [8, 40, 240] {
            let mut cache = fixture(120, count);
            cache.aggregate_store =
                Some(Arc::new(daily::DailyFifoStore::open(db.clone()).unwrap()));
            let run = |c: &NavTimelineCache| {
                let start = std::time::Instant::now();
                let r = report(c, 121 * M);
                (r, start.elapsed())
            };
            let (raw, a) = run(&cache);
            cache.config.dashboard.agg_trade_sources.insert("a".into());
            let (first, b) = run(&cache);
            let (again, c) = run(&cache);
            assert_eq!(raw, first);
            assert_eq!(raw, again);
            eprintln!("{count}/minute raw={a:?} populate={b:?} cached={c:?}");
        }
    }
}

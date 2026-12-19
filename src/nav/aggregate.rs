//! Per-minute, per-market execution deltas for the factual NAV timeline.
//! A VWAP cannot encode a partial FIFO close. Store the exact closing inventory
//! alongside directional totals and require the identical opening FIFO.
use super::*;
use crate::agg_trade::{AggTrade, Slot};
use crate::manager_db::ManagerDb;
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize)]
struct Trades {
    sides: [AggTrade; 2],
    opening: [u8; 32],
    closing: VenueState,
}

type Key = (String, i16, Option<String>);
#[derive(Serialize, Deserialize)]
struct Minute {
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

    fn project(&self, batch: &[&PreparedFill]) -> Result<Option<Minute>> {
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
                row.sides[usize::from(f.side == Side::Sell)].add(qty, e.price, rate);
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
        Ok(Some(Minute {
            source_id: self.source_id.clone(),
            open_ts_us: batch[0].fill_ts_us().div_euclid(crate::kline::MINUTE_US)
                * crate::kline::MINUTE_US,
            rows,
        }))
    }

    fn minute_slot<'a>(&self, batch: &[&PreparedFill], db: &'a ManagerDb) -> Slot<'a> {
        let mut hash = Sha256::new();
        hash.update(b"factual-minute-v1");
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

    pub(super) fn apply_minute(&mut self, batch: &[&PreparedFill], db: &ManagerDb) -> Result<()> {
        let first = batch[0].fill_ts_us();
        let last = batch.last().unwrap().fill_ts_us();
        self.advance_allocations(first, false)?;
        self.activate_snapshot_at(first);
        // An ownership boundary inside the bucket needs exact interleaving.
        if self
            .allocations
            .get(self.next_allocation)
            .is_some_and(|a| a.snapshot_ts_us < last)
            || batch.len() < 24
            || batch.iter().any(|f| !matches!(f.event.venue_code, 0..=3))
        {
            for f in batch {
                self.apply_fill(f)?;
            }
            return Ok(());
        }
        let slot = self.minute_slot(batch, db);
        let minute = if let Some(rows) = slot.read::<Minute>()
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
        for ((symbol, venue, owner), row) in minute.rows {
            if let Some(owner) = owner {
                self.strategy_states
                    .insert((owner, symbol, venue), row.closing);
            } else {
                self.latest_marks
                    .insert((symbol.clone(), venue), row.closing.latest_fill_price);
                self.states.insert((symbol, venue), row.closing);
            }
        }
        Ok(())
    }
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
                    tick_interval_us: Some(M),
                },
                false,
                None,
                false,
                None,
            )
            .unwrap()
    }

    #[test]
    fn agg_trade_preserves_paced_legs_fees_reversals_and_partial_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let db = ManagerDb::open(dir.path()).unwrap();
        let mut cache = fixture(2, 24);
        let raw = report(&cache, 3 * M);
        let partial = report(&cache, 2 * M + 9);
        cache.aggregate_store = Some(Arc::new(daily::DailyFifoStore::open(db.clone()).unwrap()));
        assert_eq!(report(&cache, 3 * M), raw);
        let p = &cache.sources[&("a".to_string(), false)].prepared;
        let mut state = initial_timeline_state(&cache.config.sources[0], p).unwrap();
        let batch = p.fill_events.iter().skip(24).take(24).collect::<Vec<_>>();
        let slot = state.minute_slot(&batch, &db);
        assert!(slot.read::<Minute>().is_none());
        cache.config.dashboard.agg_trade_sources.insert("a".into());
        assert_eq!(report(&cache, 3 * M), raw);
        assert_eq!(report(&cache, 3 * M), raw);
        assert_eq!(report(&cache, 2 * M + 9), partial);
        let minute = slot.read::<Minute>().unwrap();
        assert_eq!(minute.open_ts_us, 2 * M);
        assert!(
            state
                .minute_slot(&p.fill_events.iter().take(24).collect::<Vec<_>>(), &db)
                .read::<Minute>()
                .is_none()
        );
        let rows = minute.rows;
        assert_eq!(rows.len(), 3);
        let [buy, sell] = rows[&("BTCUSDT".into(), 1, None)].sides;
        assert_eq!(
            (buy.count, sell.count, buy.quantity, sell.quantity),
            (12, 12, 18., 18.)
        );
        assert_eq!(
            buy.vwap,
            Some((101. + 108. * 2. + 105. + 104. * 2. + 109. + 112. * 2.) / 9.)
        );
        assert!(buy.fee > 0.);
        assert_eq!(
            rows[&("BTCUSDT".into(), 1, Some("alpha".into()))].sides[0].quantity,
            12.
        );
        // An older late fill changes the opening, without changing this minute's key.
        state.apply_fill(batch[0]).unwrap();
        let mut expected = state.clone();
        for f in &batch {
            expected.apply_fill(f).unwrap();
        }
        state.apply_minute(&batch, &db).unwrap();
        assert_eq!(
            rmp_serde::to_vec(&state).unwrap(),
            rmp_serde::to_vec(&expected).unwrap()
        );
        state.fee_rates.taker += 0.001;
        assert!(state.minute_slot(&batch, &db).read::<Minute>().is_none());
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

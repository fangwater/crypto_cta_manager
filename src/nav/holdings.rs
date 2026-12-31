//! Account holdings at one instant, from the same ledger as the NAV.
use super::*;

impl NavTimelineCache {
    /// Net base quantity by Exec target symbol and venue after the last fill at
    /// or before `ts_us`. Flat markets are left out.
    pub fn positions_at(
        &self,
        source_id: &str,
        ts_us: i64,
    ) -> Result<BTreeMap<(String, i16), f64>> {
        let ids = [source_id.to_owned()];
        if self.needs_history(&ids, Some(ts_us)) {
            let _budget = daily::replay_lock();
            return self
                .restore_window(&ids, Some(ts_us), ts_us, true)?
                .positions_at(source_id, ts_us);
        }
        let source = select_sources(&self.config, &ids)?[0];
        let cached = self
            .sources
            .get(&(source_id.to_owned(), true))
            .context("NAV source unavailable")?;
        let prepared = &cached.prepared;
        anyhow::ensure!(
            prepared.snapshot_ts_us.is_none_or(|start| start <= ts_us),
            "requested time precedes the account's opening snapshot"
        );
        let next = cached.checkpoints.partition_point(|cp| cp.ts_us <= ts_us);
        let checkpoint = next.checked_sub(1).map(|at| &cached.checkpoints[at]);
        let mut state = match checkpoint {
            Some(checkpoint) => checkpoint.state.clone(),
            None => initial_timeline_state(source, prepared)?,
        };
        let first = checkpoint.map_or(0, |checkpoint| checkpoint.next_fill);
        let last = fill_partition_point(&prepared.fill_events, |fill| fill.fill_ts_us() <= ts_us);
        for fill in prepared.fill_events.take(last).skip(first.min(last)) {
            state.apply_fill(&fill)?;
        }
        state.activate_snapshot_at(ts_us);
        let mut positions = BTreeMap::<(String, i16), f64>::new();
        for ((symbol, venue), market) in &state.states {
            anyhow::ensure!(!market.fifo.inverse, "inverse contracts are not supported");
            let net = market.fifo.long_quantity(1.0) - market.fifo.short_quantity(1.0);
            let symbol = crate::exec_routing::target_symbol(symbol, *venue);
            *positions.entry((symbol, *venue)).or_default() += net;
        }
        positions.retain(|_, quantity| {
            *quantity = decimal_lots(*quantity);
            *quantity != 0.0
        });
        Ok(positions)
    }
}

/// Summed decimal lots leave float dust that grows with the quantity: take the
/// shortest decimal within that dust, at most eight places.
fn decimal_lots(quantity: f64) -> f64 {
    let dust = (quantity.abs() * 1e-12).max(5e-9);
    (0..=8)
        .map(|places| {
            let scale = 10_f64.powi(places);
            (quantity * scale).round() / scale
        })
        .find(|rounded| (rounded - quantity).abs() <= dust)
        .unwrap_or(quantity)
}

#[cfg(test)]
mod tests {
    use super::decimal_lots;

    #[test]
    fn float_dust_is_removed_without_losing_lots() {
        assert_eq!(decimal_lots(-3_156_027.999_999_99), -3_156_028.0);
        assert_eq!(decimal_lots(4_004.800_000_000_001), 4_004.8);
        assert_eq!(decimal_lots(0.1 + 0.2), 0.3);
        assert_eq!(decimal_lots(-101.534), -101.534);
        assert_eq!(decimal_lots(0.000_000_01), 0.000_000_01);
        assert_eq!(decimal_lots(3e-10), 0.0);
    }
}

//! Read-only, reviewed account fills from a retired execution store. The old
//! generation ends at the first live anchor. Strategy ledgers keep their own cuts.
use super::*;
use std::path::Path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct History {
    #[serde(default)]
    pub restored_to_execution_store: bool,
    pub opening: Anchor,
    pub successor: Anchor,
    pub fills: Vec<Fill>,
}

impl History {
    pub fn load(path: &Path) -> Result<BTreeMap<String, Self>> {
        let entries: Vec<Self> = serde_json::from_reader(std::fs::File::open(path)?)?;
        let mut histories = BTreeMap::new();
        for entry in entries {
            entry.validate()?;
            ensure!(
                histories
                    .insert(entry.opening.source_id.clone(), entry)
                    .is_none(),
                "duplicate historical NAV source"
            );
        }
        Ok(histories)
    }

    pub fn matches(&self, anchor: &Anchor) -> bool {
        self.successor == *anchor
    }

    /// The migrated prefix precedes the successor's opening inventory. Once
    /// restored, use its actual RocksDB rows and verify them against the manifest.
    pub fn replay(
        &self,
        successor: &Anchor,
        fills: &mut Vec<Fill>,
        start: i64,
        end: i64,
    ) -> Result<Anchor> {
        ensure!(self.matches(successor), "historical NAV successor changed");
        let expected = &self.fills[..self.fills.partition_point(|f| f.received_us <= end)];
        let pre = fills.partition_point(|f| f.received_us < successor.snapshot_us);
        ensure!(
            fills[pre..]
                .iter()
                .all(|f| f.source_id == successor.source_id
                    && f.key_us > successor.trades_key
                    && f.received_us >= successor.snapshot_us
                    && f.trading_day >= successor.trading_day),
            "historical and live fills overlap or belong to a different cut"
        );
        if self.restored_to_execution_store {
            ensure!(pre == expected.len(), "restored trade prefix is incomplete");
            for (actual, old) in fills[..pre].iter_mut().zip(expected) {
                ensure!(
                    actual.source_id == old.source_id
                        && actual.key_us == old.key_us
                        && actual.received_us == old.received_us
                        && actual.trading_day == old.trading_day
                        && actual.venue == old.venue
                        && actual.symbol == old.symbol
                        && actual.trade_id == old.trade_id
                        && actual.side == old.side
                        && actual.offset == old.offset
                        && actual.lots == old.lots
                        && actual.price == old.price,
                    "restored trade conflicts with verified history"
                );
                // The historical rate remains the independent comparison even
                // when the restored execution row already carries the settled fee.
                actual.archived_fee_rate.clone_from(&old.archived_fee_rate);
            }
        } else {
            ensure!(pre == 0, "unexpected trade before the successor cut");
        }
        if start >= successor.snapshot_us {
            fills.drain(..pre);
            return Ok(successor.clone());
        }
        if !self.restored_to_execution_store {
            fills.extend_from_slice(expected);
        }
        let mut opening = self.opening.clone();
        opening.trades_key = 0;
        Ok(opening)
    }

    pub(super) fn validate(&self) -> Result<()> {
        let old = &self.opening;
        let next = &self.successor;
        old.validate()?;
        next.validate()?;
        ensure!(
            old.source_id == next.source_id
                && old.store_id != next.store_id
                && old.snapshot_us < next.snapshot_us
                && old.trading_day <= next.trading_day
                && self.fills.len() <= 250_000,
            "invalid historical NAV handover"
        );
        let mut ledgers = BTreeMap::<Market, MarketLedger>::new();
        for p in &old.positions {
            ledgers
                .entry((p.venue.clone(), p.symbol.clone()))
                .or_default()
                .seed(p, &old.trading_day);
        }
        let mut ids = BTreeSet::new();
        let mut previous = None;
        for f in &self.fills {
            reference::valid_day(&f.trading_day)?;
            super::super::validate_market(&format!("{}:{}", f.venue, f.symbol))?;
            ensure!(
                f.source_id == old.source_id
                    && f.key_us > old.trades_key
                    && (old.snapshot_us..next.snapshot_us).contains(&f.received_us)
                    && (old.trading_day.as_str()..=next.trading_day.as_str())
                        .contains(&f.trading_day.as_str())
                    && previous.is_none_or(|last| last < (f.received_us, f.key_us))
                    && f.lots > 0
                    && f.price.is_finite()
                    && f.price > 0.0
                    && f.commission_cny.is_none_or(f64::is_finite)
                    && f.archived_fee_rate
                        .as_ref()
                        .is_none_or(|rate| rate.per_lot.is_finite()
                            && rate.notional_rate.is_finite()
                            && f.commission_cny.is_none())
                    && !f.trade_id.trim().is_empty()
                    && ids.insert((&f.venue, &f.symbol, &f.trading_day, &f.trade_id, f.side)),
                "invalid or duplicate archived fill"
            );
            previous = Some((f.received_us, f.key_us));
            ledgers
                .entry((f.venue.clone(), f.symbol.clone()))
                .or_default()
                .apply(f)?;
        }
        let mut inventory = BTreeMap::new();
        for (market, ledger) in ledgers {
            for side in [Side::Buy, Side::Sell] {
                let mut qty = (0, 0);
                for lot in ledger.position(side) {
                    if lot.day.as_deref() == Some(&next.trading_day) {
                        qty.0 += lot.lots;
                    } else {
                        qty.1 += lot.lots;
                    }
                }
                if qty != (0, 0) {
                    inventory.insert((market.clone(), side), qty);
                }
            }
        }
        let expected = next
            .positions
            .iter()
            .map(|p| {
                (
                    ((p.venue.clone(), p.symbol.clone()), p.side),
                    (p.today, p.yesterday),
                )
            })
            .collect();
        ensure!(
            inventory == expected,
            "historical replay disagrees with successor gross today/yesterday inventory"
        );
        Ok(())
    }
}

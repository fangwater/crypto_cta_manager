//! Each block covers 64 minute slots. The bitmap supplies both timestamps and
//! presence, and the values array contains only observed candles, in time order.
use std::collections::BTreeMap;
use std::ops::Range;

use super::{Kline, MINUTE_US};

#[derive(Default)]
pub(super) struct HotCandles {
    blocks: BTreeMap<i64, Block>,
}

#[derive(Clone, Copy)]
struct Values {
    ohlc: [f64; 4],
    base_volume: f64,
    quote_volume: f64,
    trades: u64,
}

impl Values {
    fn at(self, open_ts_us: i64) -> Kline {
        let [open, high, low, close] = self.ohlc;
        Kline {
            open_ts_us,
            open,
            high,
            low,
            close,
            base_volume: self.base_volume,
            quote_volume: self.quote_volume,
            trades: self.trades,
        }
    }
}

struct Block {
    mask: u64,
    values: Vec<Values>,
}

const WIDTH: i64 = u64::BITS as i64;

fn first_minute(ts: i64) -> i64 {
    ts.div_euclid(MINUTE_US) + i64::from(ts.rem_euclid(MINUTE_US) != 0)
}

impl HotCandles {
    fn slot(&self, ts: i64) -> Option<(&Block, u64)> {
        if ts % MINUTE_US != 0 {
            return None;
        }
        let minute = ts.div_euclid(MINUTE_US);
        let block = self.blocks.get(&minute.div_euclid(WIDTH))?;
        let bit = 1_u64 << minute.rem_euclid(WIDTH);
        (block.mask & bit != 0).then_some((block, bit))
    }

    pub(super) fn contains(&self, ts: i64) -> bool {
        self.slot(ts).is_some()
    }

    pub(super) fn get(&self, ts: i64) -> Option<Kline> {
        let (block, bit) = self.slot(ts)?;
        let rank = (block.mask & (bit - 1)).count_ones() as usize;
        Some(block.values[rank].at(ts))
    }

    pub(super) fn insert(&mut self, bar: Kline) -> Option<Kline> {
        debug_assert_eq!(bar.open_ts_us % MINUTE_US, 0);
        let minute = bar.open_ts_us.div_euclid(MINUTE_US);
        let block = self
            .blocks
            .entry(minute.div_euclid(WIDTH))
            .or_insert_with(|| Block {
                mask: 0,
                values: Vec::with_capacity(1),
            });
        let bit = 1_u64 << minute.rem_euclid(WIDTH);
        let index = (block.mask & (bit - 1)).count_ones() as usize;
        let values = Values {
            ohlc: [bar.open, bar.high, bar.low, bar.close],
            base_volume: bar.base_volume,
            quote_volume: bar.quote_volume,
            trades: bar.trades,
        };
        if block.mask & bit != 0 {
            return Some(std::mem::replace(&mut block.values[index], values).at(bar.open_ts_us));
        }
        block.mask |= bit;
        block.values.insert(index, values);
        None
    }

    fn slices(&self, range: Range<i64>) -> impl Iterator<Item = (i64, u64, &[Values])> {
        let first = first_minute(range.start);
        let end = first_minute(range.end).max(first);
        self.blocks
            .range(first.div_euclid(WIDTH)..=end.div_euclid(WIDTH))
            .map(move |(&block_id, block)| {
                let base = block_id * WIDTH;
                let before = lower_bits(first - base) & block.mask;
                let through = lower_bits(end - base) & block.mask;
                (
                    base,
                    through & !before,
                    &block.values[before.count_ones() as usize..through.count_ones() as usize],
                )
            })
    }

    pub(super) fn len(&self) -> usize {
        self.blocks.values().map(|block| block.values.len()).sum()
    }

    pub(super) fn count(&self, range: Range<i64>) -> usize {
        self.slices(range).map(|(_, _, values)| values.len()).sum()
    }

    pub(super) fn range(&self, range: Range<i64>) -> impl Iterator<Item = Kline> {
        self.slices(range).flat_map(|(base, mut mask, values)| {
            values.iter().map(move |values| {
                let minute = base + i64::from(mask.trailing_zeros());
                mask &= mask - 1;
                values.at(minute * MINUTE_US)
            })
        })
    }

    pub(super) fn prune_before(&mut self, cutoff: i64) {
        let minute = first_minute(cutoff);
        let boundary = minute.div_euclid(WIDTH);
        while self
            .blocks
            .first_key_value()
            .is_some_and(|(&id, _)| id < boundary)
        {
            self.blocks.pop_first();
        }
        if let Some(block) = self.blocks.get_mut(&boundary) {
            let expired = lower_bits(minute.rem_euclid(WIDTH)) & block.mask;
            block.values.drain(..expired.count_ones() as usize);
            block.mask &= !expired;
            if block.mask == 0 {
                self.blocks.remove(&boundary);
            }
        }
    }
}

fn lower_bits(end: i64) -> u64 {
    match end {
        ..=0 => 0,
        WIDTH.. => u64::MAX,
        n => (1_u64 << n) - 1,
    }
}

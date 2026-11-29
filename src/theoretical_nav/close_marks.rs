//! Chronological curve replay only needs one block of exact close prices at a
//! time. Each valuation minute uses the candle that closed at its beginning.
use super::{KlineStore, MINUTE_US};
use anyhow::Result;
use rayon::prelude::*;
use std::time::{Duration, Instant};

pub(super) struct CloseMarks<'a> {
    store: &'a KlineStore,
    symbols: &'a [String],
    first: i64,
    end: i64,
    last_minute: i64,
    block_minutes: i64,
    series: Vec<Vec<f64>>,
    pub(super) scan_time: Duration,
}

impl<'a> CloseMarks<'a> {
    pub(super) fn new(
        store: &'a KlineStore,
        symbols: &'a [String],
        start: i64,
        end: i64,
    ) -> Result<Self> {
        let first = start.div_euclid(MINUTE_US);
        let last_minute = end.div_euclid(MINUTE_US);
        let block_minutes = if end.saturating_sub(start) > crate::nav::daily::MEMORY_WINDOW_US {
            crate::kline::DAY_US / MINUTE_US
        } else {
            last_minute - first + 1
        };
        let mut prices = Self {
            store,
            symbols,
            first,
            end: first,
            last_minute,
            block_minutes,
            series: vec![Vec::new(); symbols.len()],
            scan_time: Duration::ZERO,
        };
        prices.load(first)?;
        Ok(prices)
    }

    pub(super) fn load(&mut self, minute: i64) -> Result<()> {
        if (self.first..self.end).contains(&minute) {
            return Ok(());
        }
        let began = Instant::now();
        let end = (minute + self.block_minutes).min(self.last_minute + 1);
        let first_open = (minute - 1) * MINUTE_US;
        let end_open = (end - 1) * MINUTE_US;
        crate::analysis::run(|| {
            self.series
                .par_iter_mut()
                .zip(self.symbols)
                .try_for_each(|(closes, symbol)| {
                    // Reuse the allocation, clearing previous prices even for gaps.
                    closes.clear();
                    closes.resize((end - minute) as usize, 0.0);
                    self.store
                        .visit_minutes(symbol, first_open, end_open, |bar| {
                            closes[((bar.open_ts_us - first_open) / MINUTE_US) as usize] =
                                bar.close;
                        })
                })
        })?;
        self.first = minute;
        self.end = end;
        self.scan_time += began.elapsed();
        Ok(())
    }

    pub(super) fn buffer_bytes(&self) -> usize {
        self.series
            .iter()
            .map(|row| row.capacity() * std::mem::size_of::<f64>())
            .sum()
    }

    pub(super) fn price(&self, market: usize, minute: i64) -> f64 {
        self.series[market][(minute - self.first) as usize]
    }
}

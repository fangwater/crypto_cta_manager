//! Stream overlapping schedules in archive order. Memory holds one cursor per
//! active delta plus one flag per minute, never a sorted row per virtual fill.
use super::*;

struct Active {
    index: usize,
    first: i64,
    last: i64,
    equal_quantity: Option<f64>,
}

pub(super) struct MinuteSweep<'a> {
    deltas: &'a [VirtualDelta],
    schedules: &'a [Option<Arc<PricedWindow>>],
    next: usize,
    active: Vec<Active>,
}

impl<'a> MinuteSweep<'a> {
    pub fn new(deltas: &'a [VirtualDelta], schedules: &'a [Option<Arc<PricedWindow>>]) -> Self {
        Self {
            deltas,
            schedules,
            next: 0,
            active: Vec::new(),
        }
    }

    // All non-instant schedules start at a complete minute. Later signals
    // never start earlier, but a short schedule can finish before a long one.
    pub fn visit(
        &mut self,
        ts: i64,
        mut fill: impl FnMut(usize, f64, f64) -> Result<()>,
    ) -> Result<()> {
        if ts.rem_euclid(MINUTE_US) != 0 {
            return Ok(());
        }
        self.active.retain(|a| a.last >= ts);
        while let Some(delta) = self.deltas.get(self.next) {
            let first = delta.slice_ts_us(0);
            if first > ts {
                break;
            }
            let last = delta.execution_ts_us();
            if last >= ts
                && let Some(priced) = &self.schedules[self.next]
            {
                // The TWAP quantity is constant across traded minutes. A
                // mixed RapidX VWAP reference still needs per-minute weights.
                let equal_quantity = (delta.execution_model != ExecutionModel::Vwap3m).then(|| {
                    delta.delta_qty / (delta.execution_model.sample_count() - priced.skipped) as f64
                });
                self.active.push(Active {
                    index: self.next,
                    first,
                    last,
                    equal_quantity,
                });
            }
            self.next += 1;
        }
        for a in &self.active {
            let slice = ((ts - a.first) / MINUTE_US) as usize;
            let schedule = self.schedules[a.index].as_ref().unwrap();
            if let Some(price) = schedule.price(slice) {
                let qty = a
                    .equal_quantity
                    .unwrap_or_else(|| schedule.quantity(self.deltas[a.index].delta_qty, slice));
                fill(a.index, qty, price)?;
            }
        }
        Ok(())
    }

    pub fn prepare(
        &mut self,
        start: i64,
        end: i64,
        carry: &mut CarriedInventory,
        used: &mut [bool],
    ) -> Result<Vec<(i64, usize, usize)>> {
        debug_assert!(
            self.deltas
                .windows(2)
                .all(|p| (p[0].received_at_us, p[0].seq) <= (p[1].received_at_us, p[1].seq))
        );
        let first = first_complete_open(start);
        let mut ts = self.deltas.first().map_or(first, |d| d.slice_ts_us(0));
        if ts < start {
            // Resolve inventory keys once per crossing delta. Add slices in
            // their original time order to preserve floating-point results.
            let mut indices = BTreeMap::new();
            let mut amounts = Vec::new();
            let destinations = self
                .deltas
                .iter()
                .take_while(|d| d.slice_ts_us(0) < start)
                .map(|d| {
                    let key = d.inventory_key();
                    let amount = carry.get(&key).copied().unwrap_or_default();
                    *indices.entry(key).or_insert_with(|| {
                        amounts.push(amount);
                        amounts.len() - 1
                    })
                })
                .collect::<Vec<_>>();
            while ts < start {
                self.visit(ts, |index, qty, _| {
                    amounts[destinations[index]] += qty;
                    Ok(())
                })?;
                ts += MINUTE_US;
            }
            for (key, index) in indices {
                carry.insert(key, amounts[index]);
            }
        }
        let mut minutes = vec![false; ((end - first).div_euclid(MINUTE_US) + 1) as usize];
        for (index, delta) in self.deltas.iter().enumerate() {
            let Some(priced) = &self.schedules[index] else {
                continue;
            };
            let open = delta.slice_ts_us(0);
            let from = first.max(open);
            let to = delta.execution_ts_us().min(end);
            if from > to {
                continue;
            }
            let offset = ((from - first) / MINUTE_US) as usize;
            let begin = ((from - open) / MINUTE_US) as usize;
            let len = ((to - from) / MINUTE_US) as usize + 1;
            let range = &mut minutes[offset..offset + len];
            if priced.skipped == 0 {
                used[index] = true;
                range.fill(true);
            } else {
                for (i, tick) in range.iter_mut().enumerate() {
                    if priced.price(begin + i).is_some() {
                        used[index] = true;
                        *tick = true;
                    }
                }
            }
        }
        Ok(minutes
            .into_iter()
            .enumerate()
            .filter(|(_, active)| *active)
            .map(|(i, _)| (first + i as i64 * MINUTE_US, 0, 0))
            .collect())
    }
}

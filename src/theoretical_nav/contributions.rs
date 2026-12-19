//! Pure FIFO contributions, before the account's sampling or factual overlay.
//! A block can resume another query only if its complete opening book matches.
//! Immutable price windows act as generation tokens, including for provisional
//! weights. Marks are always evaluated on the requesting account's own axis.
use super::*;
use crate::agg_trade::{AggTrade, BUCKET_US, Slot};
use crate::manager_db::ManagerDb;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Weak;

const HOUR: i64 = 60 * MINUTE_US;
// A slice stamped 10:05 was executed over [10:04, 10:05). Keep it
// in the same five-minute and hour block as the four preceding slices.
fn execution_hour(ts: i64) -> i64 {
    ts.saturating_sub(1).div_euclid(HOUR)
}

fn bucket_index(ts: i64) -> usize {
    (ts.saturating_sub(1).rem_euclid(HOUR) / BUCKET_US) as usize
}

const LIMIT: usize = 48 * 1024 * 1024;
type Market = (
    SymbolState,
    VecDeque<FifoLot>,
    usize,
    Inventory,
    Option<usize>,
);
type Key = (i64, usize, u32, u64);

#[derive(Default)]
pub(super) struct Cache {
    entries: Mutex<Entries>,
    disk: Option<(BTreeSet<String>, ManagerDb)>,
    #[cfg(test)]
    pub disk_hits: AtomicU64,
    #[cfg(test)]
    pub hits: AtomicU64,
}

#[derive(Default)]
struct Entries {
    by_key: HashMap<Key, Arc<Block>>,
    order: VecDeque<Key>,
    bytes: usize,
}

impl Cache {
    pub(super) fn new(sources: BTreeSet<String>, db: ManagerDb) -> Self {
        Self {
            disk: (!sources.is_empty()).then_some((sources, db)),
            ..Default::default()
        }
    }

    pub(super) fn covers(&self, deltas: &[VirtualDelta]) -> bool {
        self.disk.as_ref().is_some_and(|(sources, _)| {
            !deltas.is_empty() && deltas.iter().all(|d| sources.contains(&d.source_id))
        })
    }

    fn insert(&self, key: Key, block: Arc<Block>) {
        let mut entries = self.entries.lock().unwrap();
        if let Some(old) = entries.by_key.insert(key, block.clone()) {
            entries.bytes -= old.bytes;
        } else {
            entries.order.push_back(key);
        }
        entries.bytes += block.bytes;
        while entries.bytes > LIMIT {
            let key = entries.order.pop_front().unwrap();
            entries.bytes -= entries.by_key.remove(&key).unwrap().bytes;
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Point {
    inventory: Inventory,
    open: bool,
    gross_realized: f64,
    fee: f64,
}

impl Point {
    fn new(m: &Market) -> Self {
        Self {
            inventory: m.3,
            open: !m.1.is_empty(),
            gross_realized: m.0.realized_pnl_before_fee_quote,
            fee: m.0.estimated_trading_fee_quote,
        }
    }

    fn value(&self, scale: f64, mark: f64) -> Result<Option<(f64, f64)>> {
        if self.open && mark <= 0.0 {
            return Ok(None);
        }
        let floating = if self.open {
            self.inventory.scaled(scale).floating(mark)?
        } else {
            0.
        };
        Ok(Some((
            self.gross_realized * scale + floating,
            self.fee * scale,
        )))
    }
}

struct Input {
    // Weak prevents pointer reuse without keeping retired candle data alive.
    window: Weak<PricedWindow>,
    strategy: String,
    received: i64,
    seq: u32,
    minutes: usize,
    quantity: f64,
    fee: f64,
}

impl Input {
    fn new(d: &VirtualDelta, p: &Arc<PricedWindow>) -> Self {
        Self {
            window: Arc::downgrade(p),
            strategy: d.strategy_name.clone(),
            received: d.received_at_us,
            seq: d.seq,
            minutes: d.execution_model.sample_count(),
            quantity: d.scheduled_quantity(p) / (p.minutes() - p.skipped) as f64,
            fee: d.fee_rate,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Book(SymbolState, VecDeque<FifoLot>, Inventory);

fn scaled(mut s: SymbolState, k: f64) -> SymbolState {
    s.net_quantity *= k;
    s.realized_pnl_before_fee_quote *= k;
    s.estimated_trading_fee_quote *= k;
    s
}

impl Book {
    fn capture(m: &Market) -> Self {
        Self(m.0, m.1.clone(), m.3)
    }

    fn matches(&self, m: &Market, k: f64) -> bool {
        scaled(self.0, k) == m.0
            && self.2.scaled(k) == m.3
            && self.1.len() == m.1.len()
            && self.1.iter().zip(&m.1).all(|(x, y)| {
                x.seq == y.seq && x.quantity * k == y.quantity && x.entry_price == y.entry_price
            })
    }

    fn restore(&self, m: &mut Market, k: f64) {
        m.0 = scaled(self.0, k);
        m.3 = self.2.scaled(k);
        m.1.clone_from(&self.1);
        if k != 1.0 {
            for lot in &mut m.1 {
                lot.quantity *= k;
            }
        }
    }
}

struct Block {
    start: i64,
    inputs: Vec<Input>,
    before: Book,
    after: Book,
    points: Vec<Point>,
    scalable: bool,
    bytes: usize,
}

impl Block {
    fn reuse(&self, start: i64, len: usize, inputs: &[Input], m: &Market) -> Option<f64> {
        if self.start != start || self.points.len() != len || self.inputs.len() != inputs.len() {
            return None;
        }
        // Binary scaling preserves rounding of FIFO operations. Reject a change
        // of ratio anywhere in the block, even on one archived target.
        let k = if inputs[0].quantity == self.inputs[0].quantity {
            1.0
        } else {
            inputs[0].quantity / self.inputs[0].quantity
        };
        if k != 1.0
            && (!self.scalable
                || !(0.0625..=16.0).contains(&k)
                || k.to_bits() & ((1_u64 << 52) - 1) != 0)
        {
            return None;
        }
        if !self.inputs.iter().zip(inputs).all(|(a, b)| {
            a.window.ptr_eq(&b.window)
                && a.strategy == b.strategy
                && a.received == b.received
                && a.seq == b.seq
                && a.minutes == b.minutes
                && a.quantity * k == b.quantity
                && a.fee == b.fee
        }) {
            return None;
        }
        self.before.matches(m, k).then_some(k)
    }
}

enum Row {
    Idle(Point),
    Active(Arc<Block>, f64, Point),
}

pub(super) struct Replay<'a> {
    cache: &'a Cache,
    deltas: &'a [VirtualDelta],
    schedules: &'a [Option<Arc<PricedWindow>>],
    // Each signal belongs to at most two consecutive hour blocks.
    work: Vec<Vec<Vec<usize>>>,
    rows: Vec<Row>,
    first: i64,
    start: i64,
    end: i64,
    current: i64,
    pub hits: usize,
    pub misses: usize,
}

// One binding and market. Directional trades use five-minute buckets.
// Points preserve the original NAV sampling axis, including partial closes.
#[derive(Serialize, Deserialize)]
struct Hour {
    market: MarketKey,
    first_ts_us: i64,
    sides: Vec<[AggTrade; 2]>,
    points: Vec<Point>,
    after: Book,
    scalable: bool,
}

impl<'a> Replay<'a> {
    pub fn new(
        cache: &'a Cache,
        deltas: &'a [VirtualDelta],
        schedules: &'a [Option<Arc<PricedWindow>>],
        indices: &[usize],
        markets: usize,
        start: i64,
        end: i64,
    ) -> Self {
        let first = execution_hour(start);
        let mut work = vec![vec![Vec::new(); markets]; (execution_hour(end) - first + 1) as usize];
        for (i, (&market, d)) in indices.iter().zip(deltas).enumerate() {
            if market == usize::MAX {
                continue;
            }
            let last = d.open_ts_us(schedules[i].as_ref().unwrap().minutes());
            for h in execution_hour(start.max(d.slice_ts_us(0)))..=execution_hour(end.min(last)) {
                work[(h - first) as usize][market].push(i);
            }
        }
        Self {
            cache,
            deltas,
            schedules,
            work,
            rows: Vec::new(),
            first,
            start,
            end,
            current: i64::MIN,
            hits: 0,
            misses: 0,
        }
    }

    fn disk_slot(
        &self,
        jobs: &[usize],
        inputs: &[Input],
        start: i64,
        len: usize,
        before: &Book,
    ) -> Option<Slot<'a>> {
        let (enabled, db) = self.cache.disk.as_ref()?;
        let d = &self.deltas[jobs[0]];
        // Sparse blocks cost more to read than to replay. They still use
        // the existing in-memory contribution cache.
        if jobs.len() < 24
            || !enabled.contains(&d.source_id)
            || inputs.iter().all(|input| input.minutes <= 5)
        {
            return None;
        }
        let mut hash = Sha256::new();
        hash.update(b"theoretical-5m-v2");
        hash.update(rmp_serde::to_vec(&(d.inventory_key(), start, len, before)).ok()?);
        // Repeated deltas often share a schedule. Encode references as
        // deterministic ordinals, never as the addresses used to intern them.
        let mut schedules = HashMap::new();
        for (&i, input) in jobs.iter().zip(inputs) {
            let p = self.schedules[i].as_ref()?;
            hash.update((input.strategy.len() as u64).to_be_bytes());
            hash.update(input.strategy.as_bytes());
            hash.update(input.received.to_be_bytes());
            hash.update(input.seq.to_be_bytes());
            hash.update((input.minutes as u64).to_be_bytes());
            hash.update(input.quantity.to_be_bytes());
            hash.update(input.fee.to_be_bytes());
            let next = schedules.len() as u64;
            let ordinal = *schedules.entry(Arc::as_ptr(p)).or_insert(next);
            hash.update(ordinal.to_be_bytes());
            if ordinal == next {
                hash.update((p.minutes() as u64).to_be_bytes());
                let mut prices = [0u8; 60 * 8];
                for slice in 0..p.minutes() {
                    prices[slice * 8..slice * 8 + 8]
                        .copy_from_slice(&p.price(slice).unwrap_or(0.).to_be_bytes());
                }
                hash.update(&prices[..p.minutes() * 8]);
            }
        }
        Some(Slot::new(db, hash))
    }

    pub fn advance(&mut self, ts: i64, markets: &mut [Market], count: &mut usize) -> Result<()> {
        let hour = execution_hour(ts);
        if self.current == hour {
            return Ok(());
        }
        self.current = hour;
        self.rows.clear();
        let from = first_complete_open(self.start.max(hour * HOUR + 1));
        let through = self.end.min((hour + 1) * HOUR);
        for (m, jobs) in markets
            .iter_mut()
            .zip(&self.work[(hour - self.first) as usize])
        {
            if jobs.is_empty() {
                self.rows.push(Row::Idle(Point::new(m)));
                continue;
            }
            // Empty leading and trailing minutes have no effect on the book.
            // A moving 1D window can still use this exact group of fills.
            let opening = Point::new(m);
            let start = from.max(self.deltas[jobs[0]].slice_ts_us(0));
            let last = jobs
                .iter()
                .map(|&i| self.deltas[i].open_ts_us(self.schedules[i].as_ref().unwrap().minutes()))
                .max()
                .unwrap();
            let len = ((through.min(last) - start).div_euclid(MINUTE_US) + 1) as usize;
            let inputs = jobs
                .iter()
                .map(|&i| Input::new(&self.deltas[i], self.schedules[i].as_ref().unwrap()))
                .collect::<Vec<_>>();
            let key = (
                hour,
                inputs[0].window.as_ptr() as usize,
                inputs[0].seq,
                inputs[0].fee.to_bits(),
            );
            let retain = m.1.len() <= 1024 && jobs.len() <= 2048;
            if retain
                && let Some(block) = self.cache.entries.lock().unwrap().by_key.get(&key).cloned()
                && let Some(k) = block.reuse(start, len, &inputs, m)
            {
                block.after.restore(m, k);
                self.rows.push(Row::Active(block, k, opening));
                self.hits += 1;
                #[cfg(test)]
                self.cache.hits.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let before = if retain {
                Book::capture(m)
            } else {
                Book::default()
            };
            let slot = if retain {
                self.disk_slot(jobs, &inputs, start, len, &before)
            } else {
                None
            };
            let first_bucket = bucket_index(start);
            let bucket_count =
                bucket_index(start + (len as i64 - 1) * MINUTE_US) + 1 - first_bucket;
            let (points, after, scalable) = if let Some(block) =
                slot.as_ref().and_then(Slot::read::<Hour>)
                && block.market == self.deltas[jobs[0]].inventory_key()
                && block.first_ts_us == start
                && block.points.len() == len
                && block.sides.len() == bucket_count
            {
                block.after.restore(m, 1.);
                self.hits += 1;
                #[cfg(test)]
                self.cache.disk_hits.fetch_add(1, Ordering::Relaxed);
                (block.points, block.after, block.scalable)
            } else {
                self.misses += 1;
                let mut sides = slot
                    .as_ref()
                    .map(|_| vec![[AggTrade::default(); 2]; bucket_count]);
                let mut scalable = true;
                let mut points = Vec::with_capacity(len);
                for j in 0..len {
                    let t = start + j as i64 * MINUTE_US;
                    for (&i, input) in jobs.iter().zip(&inputs) {
                        let slice = (t - self.deltas[i].slice_ts_us(0)).div_euclid(MINUTE_US);
                        if slice < 0 {
                            break;
                        }
                        let p = self.schedules[i].as_ref().unwrap();
                        if slice as usize >= p.minutes() {
                            continue;
                        }
                        if let Some(price) = p.price(slice as usize) {
                            *count += 1;
                            if let Some(sides) = &mut sides {
                                sides[bucket_index(t) - first_bucket]
                                    [usize::from(input.quantity < 0.)]
                                .add(input.quantity.abs(), price, input.fee);
                            }
                            m.0 = apply_checked(
                                m.0,
                                &mut m.1,
                                &mut m.3,
                                input.quantity,
                                price,
                                input.fee,
                                |x| {
                                    // A dust decision must be invariant over all admitted scales.
                                    if scalable
                                        && x != 0.0
                                        && ((ZERO_EPSILON / 16.0..=ZERO_EPSILON * 16.0)
                                            .contains(&x.abs())
                                            || !(1e-200..=1e200).contains(&x.abs()))
                                    {
                                        scalable = false;
                                    }
                                    clean_zero(x)
                                },
                            )?;
                        }
                    }
                    points.push(Point::new(m));
                }
                let retain = retain && m.1.len() <= 1024;
                let after = if retain {
                    Book::capture(m)
                } else {
                    Book::default()
                };

                if retain && let (Some(slot), Some(sides)) = (slot, sides) {
                    let hour = Hour {
                        market: self.deltas[jobs[0]].inventory_key(),
                        first_ts_us: start,
                        sides,
                        points,
                        after,
                        scalable,
                    };
                    slot.save(&hour);
                    (hour.points, hour.after, hour.scalable)
                } else {
                    (points, after, scalable)
                }
            };
            let retain = retain && m.1.len() <= 1024;
            let bytes = 512
                + (before.1.capacity() + after.1.capacity()) * size_of::<FifoLot>()
                + points.capacity() * size_of::<Point>()
                + inputs.capacity() * (size_of::<Input>() + size_of::<PricedWindow>() + 32)
                + inputs.iter().map(|i| i.strategy.capacity()).sum::<usize>();
            let block = Arc::new(Block {
                start,
                inputs,
                before,
                after,
                points,
                scalable,
                bytes,
            });
            if retain {
                self.cache.insert(key, block.clone());
            }
            self.rows.push(Row::Active(block, 1.0, opening));
        }
        Ok(())
    }

    pub fn value(&self, index: usize, ts: i64, mark: f64) -> Result<Option<(f64, f64)>> {
        match &self.rows[index] {
            Row::Idle(p) => p.value(1., mark),
            Row::Active(b, _, opening) if ts < b.start => opening.value(1., mark),
            Row::Active(b, k, _) => {
                let offset = ((ts - b.start) / MINUTE_US) as usize;
                b.points[offset.min(b.points.len() - 1)].value(*k, mark)
            }
        }
    }
}

//! Manager-owned Binance minute candles: suffixed perpetuals and bare USDT spot assets.
use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, StatusCode};
use rocksdb::{ReadOptions, WriteBatch};
use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, Notify, OnceCell, Semaphore, SemaphorePermit, watch};
use tracing::warn;

use crate::config::KlineConfig;
use crate::manager_db::ManagerDb;
use crate::theoretical_execution::ExecutionModel;

mod hot_candles;
mod priced_window;
use hot_candles::HotCandles;
pub(crate) use priced_window::PricedWindow;

pub const MINUTE_US: i64 = 60_000_000;
pub const DAY_US: i64 = 86_400_000_000;
pub const CANDLES_CF: &str = "klines_1m";
pub const VALUE_BYTES: usize = 56;
// Include the baseline candle and a five-minute execution crossing the 7D boundary.
const MEMORY_SPAN_US: i64 = 7 * DAY_US + 6 * MINUTE_US;
const PAGE_LIMIT: usize = 499;

#[derive(Clone, Debug, PartialEq)]
pub struct MinutePrices {
    pub prices: Vec<Option<f64>>,
    pub quantity_weights: Vec<f64>,
    pub execution_model: ExecutionModel,
    average_price: Option<f64>,
    pub zero_volume_skipped_sample_count: usize,
    pub zero_volume_fallback_sample_count: usize,
}
impl MinutePrices {
    pub fn priced_sample_count(&self) -> usize {
        self.prices.iter().flatten().count()
    }
    pub fn average(&self) -> Option<f64> {
        self.average_price
    }
    pub fn quantity(&self, delta: f64, index: usize) -> f64 {
        if self.prices[index].is_none() {
            return 0.0;
        }
        match self.execution_model {
            ExecutionModel::Twap5m
            | ExecutionModel::StrategyTwap(_)
            | ExecutionModel::Twap3m
            | ExecutionModel::InstantTaker => delta / self.priced_sample_count() as f64,
            ExecutionModel::Vwap3m => delta * self.quantity_weights[index],
        }
    }
    pub fn first_price(&self) -> Option<f64> {
        self.prices.iter().flatten().copied().next()
    }
}

#[derive(Default)]
struct MinuteCache {
    cutoff: i64,
    candles: HotCandles,
    prices: BTreeMap<(i64, ExecutionModel), Arc<PricedWindow>>,
    // Per market and opening minute, keep only the latest priced prefix.
    // Quantity, source, fees and the configured participation fraction never enter it.
    provisional: BTreeMap<i64, Arc<PricedWindow>>,
    longest_window: i64,
}

impl MinuteCache {
    fn insert(&mut self, candle: Kline) {
        if self.candles.insert(candle).is_some_and(|old| old != candle) {
            // A correction can invalidate a long TWAP even near its last minute.
            use std::ops::Bound::{Excluded, Included};
            let ts = candle.open_ts_us;
            let affected: Vec<_> = self
                .prices
                .range((
                    Included((ts - self.longest_window, ExecutionModel::Twap5m)),
                    Excluded((ts + 1, ExecutionModel::Twap5m)),
                ))
                .filter(|((open, model), _)| *open + model.sample_count() as i64 * MINUTE_US > ts)
                .map(|(key, _)| *key)
                .collect();
            for key in affected {
                self.prices.remove(&key);
            }
            self.provisional.retain(|&open, window| {
                ts < open || ts >= open + window.minutes() as i64 * MINUTE_US
            });
        }
    }
    fn prune(&mut self, cutoff: i64) {
        if self.cutoff >= cutoff {
            return;
        }
        self.cutoff = cutoff;
        self.candles.prune_before(cutoff);
        while self
            .provisional
            .first_key_value()
            .is_some_and(|(&ts, _)| ts < cutoff)
        {
            self.provisional.pop_first();
        }
        while self
            .prices
            .first_key_value()
            .is_some_and(|((ts, _), _)| *ts < cutoff)
        {
            self.prices.pop_first();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Kline {
    pub open_ts_us: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub base_volume: f64,
    pub quote_volume: f64,
    pub trades: u64,
}

impl Kline {
    pub fn end_ts_us(&self) -> i64 {
        self.open_ts_us + MINUTE_US
    }
    pub fn vwap(&self) -> Option<f64> {
        let price = self.quote_volume / self.base_volume;
        (self.base_volume > 0.0 && self.quote_volume > 0.0 && price.is_finite() && price > 0.0)
            .then_some(price)
    }
    fn encode(&self) -> [u8; VALUE_BYTES] {
        let mut value = [0; VALUE_BYTES];
        for (index, number) in [
            self.open,
            self.high,
            self.low,
            self.close,
            self.base_volume,
            self.quote_volume,
        ]
        .iter()
        .enumerate()
        {
            value[index * 8..index * 8 + 8].copy_from_slice(&number.to_le_bytes());
        }
        value[48..56].copy_from_slice(&self.trades.to_le_bytes());
        value
    }
    fn decode(open_ts_us: i64, value: &[u8]) -> Result<Self> {
        ensure!(
            value.len() == VALUE_BYTES,
            "invalid minute candle cache value"
        );
        let number =
            |index: usize| f64::from_le_bytes(value[index * 8..index * 8 + 8].try_into().unwrap());
        let candle = Self {
            open_ts_us,
            open: number(0),
            high: number(1),
            low: number(2),
            close: number(3),
            base_volume: number(4),
            quote_volume: number(5),
            trades: u64::from_le_bytes(value[48..56].try_into().unwrap()),
        };
        candle.validate()?;
        Ok(candle)
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            self.open_ts_us > 0 && self.open_ts_us % MINUTE_US == 0,
            "unaligned candle timestamp"
        );
        ensure!(
            [self.open, self.high, self.low, self.close]
                .iter()
                .all(|v| v.is_finite() && *v > 0.0)
                && [self.base_volume, self.quote_volume]
                    .iter()
                    .all(|v| v.is_finite() && *v >= 0.0)
                && self.high >= self.open.max(self.close)
                && self.low <= self.open.min(self.close)
                && self.high >= self.low,
            "invalid candle prices or volume"
        );
        Ok(())
    }
}

fn prefix(symbol: &str) -> Result<Vec<u8>> {
    ensure!(
        symbol.len() < 256 && crate::market_data::split_cache_symbol(symbol).is_ok(),
        "invalid market symbol"
    );
    let mut key = vec![symbol.len() as u8];
    key.extend_from_slice(symbol.as_bytes());
    Ok(key)
}
fn key(symbol: &str, open_ts_us: i64) -> Result<Vec<u8>> {
    let mut key = prefix(symbol)?;
    key.extend_from_slice(&open_ts_us.to_be_bytes());
    Ok(key)
}
#[cfg(test)]
thread_local! {
    static PRUNE_COMPACTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Smallest byte string greater than every key starting with `prefix`.
fn prefix_successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut next = prefix.to_vec();
    while let Some(last) = next.pop() {
        if last < u8::MAX {
            next.push(last + 1);
            return Some(next);
        }
    }
    None
}
pub fn first_complete_open(received_at_us: i64) -> i64 {
    received_at_us
        .saturating_add(MINUTE_US - 1)
        .div_euclid(MINUTE_US)
        * MINUTE_US
}
pub fn now_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
        .try_into()
        .unwrap_or(i64::MAX)
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CacheStatus {
    pub enabled: bool,
    pub retained_days: u32,
    pub requests: u64,
    pub fetched_candles: u64,
    pub cache_hits: u64,
    pub active_backfills: usize,
    pub last_error: Option<String>,
    pub disk_range_reads: u64,
    pub disk_batch_reads: u64,
    pub memory_candle_hits: u64,
    pub pricing_cache_hits: u64,
}
struct WeightGate {
    reservations: VecDeque<(tokio::time::Instant, u32)>,
    used: u32,
    blocked_until: tokio::time::Instant,
}

/// Bounded invalidation history. Losing old entries invalidates conservatively;
/// a candle fetched for another market/window must not discard a priced curve.
#[derive(Default)]
struct CandleChanges {
    discarded_revision: u64,
    pages: VecDeque<(u64, Option<String>, i64, i64)>,
}

impl CandleChanges {
    fn record(&mut self, revision: u64, symbol: Option<String>, start: i64, end: i64) {
        self.pages.push_back((revision, symbol, start, end));
        if self.pages.len() > 4096 {
            self.discarded_revision = self.pages.pop_front().unwrap().0;
        }
    }

    fn revision_for(&self, ranges: &BTreeMap<String, (i64, i64)>) -> u64 {
        self.pages
            .iter()
            .filter(|(_, symbol, start, end)| {
                let overlaps = |range: &(i64, i64)| *start < range.1 && range.0 < *end;
                match symbol {
                    Some(symbol) => ranges.get(symbol).is_some_and(overlaps),
                    None => ranges.values().any(overlaps),
                }
            })
            .map(|(revision, _, _, _)| *revision)
            .max()
            .unwrap_or(0)
            .max(self.discarded_revision)
    }
}
impl WeightGate {
    /// Allow concurrent requests within the budget, while enforcing it across
    /// every rolling minute (including Binance's server-directed cooldown).
    fn reserve(
        &mut self,
        now: tokio::time::Instant,
        weight: u32,
        budget: u32,
    ) -> Option<tokio::time::Instant> {
        assert!(weight <= budget);
        let window = Duration::from_secs(60);
        while let Some(&(at, expired)) = self.reservations.front() {
            if at + window > now {
                break;
            }
            self.reservations.pop_front();
            self.used -= expired;
        }
        if self.blocked_until > now {
            return Some(self.blocked_until);
        }
        if self.used + weight <= budget {
            self.reservations.push_back((now, weight));
            self.used += weight;
            return None;
        }
        let mut remaining = self.used;
        for &(at, reserved) in &self.reservations {
            remaining -= reserved;
            if remaining + weight <= budget {
                return Some(at + window);
            }
        }
        unreachable!("expiring the current reservations must release enough weight")
    }
}
// OKX history-candles has an IP burst limit in addition to the shared
// rolling minute budget. Leave headroom for other requests and network jitter.
const OKX_BURST: usize = 8;
const OKX_WINDOW: Duration = Duration::from_millis(2100);

#[derive(Default)]
struct OkxGate {
    starts: VecDeque<tokio::time::Instant>,
    blocked_until: Option<tokio::time::Instant>,
}

impl OkxGate {
    fn delayed_until(&mut self, now: tokio::time::Instant) -> Option<tokio::time::Instant> {
        while self
            .starts
            .front()
            .is_some_and(|at| *at + OKX_WINDOW <= now)
        {
            self.starts.pop_front();
        }
        let burst = (self.starts.len() >= OKX_BURST).then(|| self.starts[0] + OKX_WINDOW);
        burst.max(self.blocked_until.filter(|until| *until > now))
    }
}

struct Inner {
    db: ManagerDb,
    config: KlineConfig,
    client: OnceCell<Client>,
    egress_retry_at: AsyncMutex<tokio::time::Instant>,
    markets: Mutex<BTreeMap<String, Arc<AsyncMutex<()>>>>,
    warming: Mutex<BTreeMap<String, Arc<WarmJob>>>,
    minutes: Mutex<BTreeMap<String, Arc<Mutex<MinuteCache>>>>,
    candle_revision: AtomicU64,
    candle_changes: Mutex<CandleChanges>,
    permits: Semaphore,
    request_queue: Mutex<BTreeMap<(std::cmp::Reverse<i64>, u64), bool>>,
    okx: Mutex<OkxGate>,
    request_sequence: AtomicU64,
    request_ready: Notify,
    weight: AsyncMutex<WeightGate>,
    status: Mutex<CacheStatus>,
    // Fixed official origins in production; overridden only by in-module tests.
    api_url: String,
    spot_api_url: String,
    okex_api_url: String,
    ip_check_url: String,
}
#[derive(Clone)]
pub struct KlineStore {
    inner: Arc<Inner>,
}

// Weak handles for process memory telemetry only; never keeps a store alive.
static LIVE_STORES: Mutex<Vec<std::sync::Weak<Inner>>> = Mutex::new(Vec::new());

/// In-process minute cache sizes. Busy per-symbol caches are skipped, never waited on.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct MemoryCacheStats {
    pub symbols: usize,
    pub candles: usize,
    pub priced_windows: usize,
    pub busy_symbols: usize,
}

pub(crate) fn memory_cache_stats() -> MemoryCacheStats {
    let stores: Vec<_> = LIVE_STORES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .collect();
    let mut stats = MemoryCacheStats::default();
    for store in stores {
        let caches: Vec<_> = store.minutes.lock().unwrap().values().cloned().collect();
        for cache in caches {
            stats.symbols += 1;
            let Ok(cache) = cache.try_lock() else {
                stats.busy_symbols += 1;
                continue;
            };
            stats.candles += cache.candles.len();
            stats.priced_windows += cache.prices.len() + cache.provisional.len();
        }
    }
    stats
}

#[derive(Default)]
pub(crate) struct KlineWarmResult {
    pub errors: Vec<String>,
    pub pending: bool,
}

// A successful pass can still await the exchange's candle confirmation.
type WarmCompletion = Option<std::result::Result<bool, String>>;

struct CandlePage {
    candles: Vec<Kline>,
    confirmation_pending: bool,
}

struct WarmJob {
    range: Mutex<(i64, i64)>,
    changed: Notify,
    completion: watch::Sender<WarmCompletion>,
}

// Also remove a failed/panicked worker, so later queries can retry the missing
// candles. The identity check protects a replacement worker for the same symbol.
struct WarmJobGuard {
    store: KlineStore,
    symbol: String,
    job: Arc<WarmJob>,
}
impl Drop for WarmJobGuard {
    fn drop(&mut self) {
        let mut warming = self.store.inner.warming.lock().unwrap();
        if warming
            .get(&self.symbol)
            .is_some_and(|job| Arc::ptr_eq(job, &self.job))
        {
            warming.remove(&self.symbol);
            self.job
                .completion
                .send_replace(Some(Err("Kline backfill worker stopped".into())));
        }
    }
}

async fn wait_for_warm(mut completion: watch::Receiver<WarmCompletion>) -> Result<bool> {
    loop {
        if let Some(result) = completion.borrow_and_update().clone() {
            return result.map_err(anyhow::Error::msg);
        }
        completion
            .changed()
            .await
            .context("Kline backfill worker stopped")?;
    }
}

/// One detached worker per symbol survives HTTP cancellation. Retries extend
/// its requested range instead of queuing stale jobs behind the symbol mutex.
/// Only the waiters are cancelled after 10s; no retry records are persisted.
pub(crate) async fn warm_ranges(
    store: &KlineStore,
    ranges: BTreeMap<String, (i64, i64)>,
) -> KlineWarmResult {
    let started = std::time::Instant::now();
    let symbol_count = ranges.len();
    let mut jobs = tokio::task::JoinSet::new();
    for (symbol, range) in ranges {
        let store = store.clone();
        jobs.spawn(async move {
            // A complete query must bypass a worker for another time range.
            let (start, end) = store.closed_range(&symbol, range.0, range.1)?;
            if start >= end
                || store.count_minutes(&symbol, start, end).await?
                    == ((end - start) / MINUTE_US) as usize
            {
                store.inner.status.lock().unwrap().cache_hits += 1;
                return Ok(false);
            }
            wait_for_warm(store.warm_symbol(symbol, (start, end))).await
        });
    }
    let mut result = KlineWarmResult::default();
    let wait = async {
        while let Some(joined) = jobs.join_next().await {
            match joined.unwrap_or_else(|e| Err(e.into())) {
                Ok(pending) => result.pending |= pending,
                Err(error) => result.errors.push(error.to_string()),
            }
        }
    };
    if tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .is_err()
    {
        result.errors.push("分钟 K 线正在后台补齐".into());
        result.pending = true;
    }
    tracing::info!(
        symbol_count,
        duration_ms = started.elapsed().as_millis(),
        pending = result.pending,
        "checked Kline coverage"
    );
    result
}

struct BackfillGuard(KlineStore);
impl Drop for BackfillGuard {
    fn drop(&mut self) {
        self.0.inner.status.lock().unwrap().active_backfills -= 1;
    }
}

struct RequestQueueGuard<'a> {
    store: &'a KlineStore,
    key: (std::cmp::Reverse<i64>, u64),
}
impl Drop for RequestQueueGuard<'_> {
    fn drop(&mut self) {
        self.store
            .inner
            .request_queue
            .lock()
            .unwrap()
            .remove(&self.key);
        self.store.inner.request_ready.notify_waiters();
    }
}

struct RequestPermit<'a> {
    permit: Option<SemaphorePermit<'a>>,
    ready: &'a Notify,
}
impl Drop for RequestPermit<'_> {
    fn drop(&mut self) {
        self.permit.take();
        self.ready.notify_waiters();
    }
}

impl KlineStore {
    pub fn from_db(db: ManagerDb, config: KlineConfig) -> Result<Self> {
        config.validate()?;
        if config.enabled {
            check_trading_ips(&config)?;
        }
        db.ensure_column_family(CANDLES_CF)?;
        let status = CacheStatus {
            enabled: config.enabled,
            retained_days: config.retain_days,
            ..CacheStatus::default()
        };
        let instant = tokio::time::Instant::now();
        Ok(Self {
            inner: Arc::new(Inner {
                db,
                permits: Semaphore::new(config.concurrency),
                request_queue: Mutex::new(BTreeMap::new()),
                okx: Mutex::default(),
                request_sequence: AtomicU64::new(0),
                request_ready: Notify::new(),
                config,
                client: OnceCell::new(),
                egress_retry_at: AsyncMutex::new(instant),
                markets: Mutex::new(BTreeMap::new()),
                warming: Mutex::new(BTreeMap::new()),
                minutes: Mutex::new(BTreeMap::new()),
                candle_revision: AtomicU64::new(0),
                candle_changes: Mutex::new(CandleChanges::default()),
                weight: AsyncMutex::new(WeightGate {
                    reservations: VecDeque::new(),
                    used: 0,
                    blocked_until: instant,
                }),
                status: Mutex::new(status),
                api_url: "https://fapi.binance.com/fapi/v1/klines".into(),
                spot_api_url: "https://api.binance.com/api/v3/klines".into(),
                okex_api_url: "https://www.okx.com/api/v5/market/history-candles".into(),
                ip_check_url: "https://api.ipify.org".into(),
            }),
        })
    }
    /// Expose this store's minute cache sizes to process memory telemetry.
    fn register_memory_telemetry(&self) {
        let mut live = LIVE_STORES.lock().unwrap_or_else(|e| e.into_inner());
        live.retain(|store| store.strong_count() > 0);
        if !live
            .iter()
            .any(|store| store.as_ptr() == Arc::as_ptr(&self.inner))
        {
            live.push(Arc::downgrade(&self.inner));
        }
    }
    pub fn enabled(&self) -> bool {
        self.inner.config.enabled
    }
    pub fn cutoff_us(&self, now: i64) -> i64 {
        now.saturating_sub(i64::from(self.inner.config.retain_days) * DAY_US)
    }
    fn memory_cutoff(&self, now: i64) -> i64 {
        first_complete_open(self.cutoff_us(now).max(now - MEMORY_SPAN_US))
    }
    pub fn status(&self) -> CacheStatus {
        self.inner.status.lock().unwrap().clone()
    }
    pub fn revision(&self) -> u64 {
        self.inner.candle_revision.load(Ordering::Acquire)
    }

    pub(crate) fn range_revision(&self, ranges: &BTreeMap<String, (i64, i64)>) -> u64 {
        self.inner
            .candle_changes
            .lock()
            .unwrap()
            .revision_for(ranges)
    }

    fn warm_symbol(&self, symbol: String, range: (i64, i64)) -> watch::Receiver<WarmCompletion> {
        let mut warming = self.inner.warming.lock().unwrap();
        if let Some(job) = warming.get(&symbol) {
            let mut requested = job.range.lock().unwrap();
            let previous = *requested;
            requested.0 = requested.0.min(range.0);
            requested.1 = requested.1.max(range.1);
            if *requested != previous {
                job.changed.notify_one();
            }
            return job.completion.subscribe();
        }
        let (completion, receiver) = watch::channel(None);
        let job = Arc::new(WarmJob {
            range: Mutex::new(range),
            changed: Notify::new(),
            completion,
        });
        warming.insert(symbol.clone(), job.clone());
        let store = self.clone();
        tokio::spawn(async move {
            let _guard = WarmJobGuard {
                store: store.clone(),
                symbol: symbol.clone(),
                job: job.clone(),
            };
            loop {
                let range = *job.range.lock().unwrap();
                // A newer minute must not wait for all older holes in a long
                // historical request. Cancel that pass and resume newest-first
                // with the merged range; already saved candles remain cached.
                let result = tokio::select! {
                    result = store.ensure_range_confirmation(&symbol, range.0, range.1) =>
                        result.map_err(|error| error.to_string()),
                    _ = job.changed.notified() => continue,
                };
                let mut warming = store.inner.warming.lock().unwrap();
                if result.is_ok() && *job.range.lock().unwrap() != range {
                    // All updates received during this pass collapse into one
                    // next pass; ensure_range fetches only the remaining gaps.
                    continue;
                }
                warming.remove(&symbol);
                job.completion.send_replace(Some(result));
                break;
            }
        });
        receiver
    }
    pub fn validate_range(&self, start: i64, end: i64, now: i64) -> Result<()> {
        ensure!(
            start >= self.cutoff_us(now) && end >= start && end <= now,
            "理论数据仅支持最近 {} 天，不能查询更早或未来的区间",
            self.inner.config.retain_days
        );
        Ok(())
    }
    pub fn get(&self, symbol: &str, open: i64) -> Result<Option<Kline>> {
        if open < self.cutoff_us(now_us()) || open + MINUTE_US > now_us() {
            return Ok(None);
        }
        self.read_minutes(symbol, &[open])
            .map(|mut bars| bars.pop().flatten())
    }
    fn minute_cache(&self, symbol: &str) -> Arc<Mutex<MinuteCache>> {
        self.inner
            .minutes
            .lock()
            .unwrap()
            .entry(symbol.to_string())
            .or_default()
            .clone()
    }

    /// Sparse reads deduplicate keys and use RocksDB's batched MultiGet. Missing
    /// minutes are never cached, so later writes/queries can repair coverage.
    pub fn read_minutes(&self, symbol: &str, opens: &[i64]) -> Result<Vec<Option<Kline>>> {
        prefix(symbol)?;
        let now = now_us();
        let cache = self.minute_cache(symbol);
        let mut cache = cache.lock().unwrap();
        cache.prune(self.memory_cutoff(now));
        self.read_minutes_locked(symbol, opens, now, &mut cache)
    }

    fn read_minutes_locked(
        &self,
        symbol: &str,
        opens: &[i64],
        now: i64,
        cache: &mut MinuteCache,
    ) -> Result<Vec<Option<Kline>>> {
        let cutoff = self.cutoff_us(now);
        let wanted = opens
            .iter()
            .copied()
            .filter(|open| *open >= cutoff && *open + MINUTE_US <= now)
            .collect::<std::collections::BTreeSet<_>>();
        let missing = wanted
            .iter()
            .filter(|open| !cache.candles.contains(**open))
            .copied()
            .collect::<Vec<_>>();
        self.inner.status.lock().unwrap().memory_candle_hits +=
            (wanted.len() - missing.len()) as u64;
        let mut cold = BTreeMap::new();
        if !missing.is_empty() {
            let handle = self
                .inner
                .db
                .db()
                .cf_handle(CANDLES_CF)
                .context("minute cache disappeared")?;
            for chunk in missing.chunks(4096) {
                let keys = chunk
                    .iter()
                    .map(|open| key(symbol, *open))
                    .collect::<Result<Vec<_>>>()?;
                let mut options = ReadOptions::default();
                options.fill_cache(chunk[0] >= cache.cutoff);
                let values = self
                    .inner
                    .db
                    .db()
                    .batched_multi_get_cf_opt(&handle, &keys, true, &options);
                self.inner.status.lock().unwrap().disk_batch_reads += 1;
                for (open, value) in chunk.iter().zip(values) {
                    if let Some(value) = value? {
                        let candle = Kline::decode(*open, &value)?;
                        if *open >= cache.cutoff {
                            cache.insert(candle);
                        } else {
                            cold.insert(*open, candle);
                        }
                    }
                }
            }
        }
        Ok(opens
            .iter()
            .map(|open| {
                (*open >= cutoff && *open + MINUTE_US <= now)
                    .then(|| cache.candles.get(*open).or_else(|| cold.get(open).copied()))
                    .flatten()
            })
            .collect())
    }

    /// Complete schedules share candles, but cache each execution model separately.
    pub fn window_prices(
        &self,
        symbol: &str,
        open: i64,
        model: ExecutionModel,
    ) -> Result<Option<MinutePrices>> {
        Ok(self
            .shared_window_prices(symbol, open, model)?
            .map(|p| p.to_minute_prices()))
    }

    pub(crate) fn shared_window_prices(
        &self,
        symbol: &str,
        open: i64,
        model: ExecutionModel,
    ) -> Result<Option<Arc<PricedWindow>>> {
        self.window_or_prefix(symbol, open, model, i64::MAX, false)
    }

    pub(crate) fn window_or_prefix(
        &self,
        symbol: &str,
        open: i64,
        model: ExecutionModel,
        closed: i64,
        allow_prefix: bool,
    ) -> Result<Option<Arc<PricedWindow>>> {
        let configured = model;
        let model = if matches!(model, ExecutionModel::StrategyTwap(_))
            && open + model.sample_count() as i64 * MINUTE_US > closed
        {
            let elapsed = (closed - open).div_euclid(MINUTE_US);
            if elapsed <= 0 {
                return Ok(None);
            }
            ExecutionModel::StrategyTwap(elapsed as u32)
        } else {
            model
        };
        let count = model.sample_count();
        let now = now_us();
        if open < self.cutoff_us(now) || open + count as i64 * MINUTE_US > now {
            return Ok(None);
        }
        let cache = self.minute_cache(symbol);
        let mut cache = cache.lock().unwrap();
        cache.prune(self.memory_cutoff(now));
        if let Some(priced) = cache
            .prices
            .get(&(open, model))
            .or_else(|| {
                if model != configured {
                    cache
                        .provisional
                        .get(&open)
                        .filter(|p| p.minutes() == count)
                } else {
                    None
                }
            })
            .cloned()
        {
            self.inner.status.lock().unwrap().pricing_cache_hits += 1;
            return Ok(Some(priced));
        }
        let mut opens = vec![open; count];
        for (index, ts) in opens.iter_mut().enumerate() {
            *ts = open + index as i64 * MINUTE_US;
        }
        let candles = self.read_minutes_locked(symbol, &opens, now, &mut cache)?;
        // Never cache a shortened schedule under the full duration. Reuse
        // the same read and stop at the first gap, even if later bars exist.
        if allow_prefix
            && matches!(model, ExecutionModel::StrategyTwap(_))
            && let Some(n) = candles.iter().position(Option::is_none)
        {
            if n == 0 {
                return Ok(None);
            }
            return Ok(PricedWindow::from_candles(
                ExecutionModel::StrategyTwap(n as u32),
                &candles[..n],
            )?
            .map(Arc::new));
        }
        let Some(window) = PricedWindow::from_candles(model, &candles)? else {
            return Ok(None);
        };
        let priced = Arc::new(window);
        // Avoid retaining a separate window for every minute of a long TWAP.
        if model == configured && open >= cache.cutoff {
            cache.longest_window = cache.longest_window.max(count as i64 * MINUTE_US);
            cache.prices.insert((open, model), priced.clone());
            if matches!(model, ExecutionModel::StrategyTwap(_))
                && cache
                    .provisional
                    .get(&open)
                    .is_some_and(|p| p.minutes() <= count)
            {
                cache.provisional.remove(&open);
            }
        } else if model != configured && open >= cache.cutoff && count <= 60 {
            // A gap above returns early. Only a fully priced, closed prefix can
            // be shared by another account. Bound memory even under clock skew.
            cache.provisional.insert(open, priced.clone());
            while cache.provisional.len() > 64 {
                cache.provisional.pop_first();
            }
        }
        Ok(Some(priced))
    }
    pub fn scan(&self, symbol: &str, start: i64, end: i64) -> Result<Vec<Kline>> {
        let mut bars = Vec::new();
        self.visit_minutes(symbol, start, end, |bar| bars.push(bar))?;
        Ok(bars)
    }

    /// Visit closed candles in key order. Stream the older prefix directly from
    /// disk and reuse only the recent suffix across queries.
    pub(crate) fn visit_minutes(
        &self,
        symbol: &str,
        start: i64,
        end: i64,
        mut visit: impl FnMut(Kline),
    ) -> Result<()> {
        let now = now_us();
        let start = first_complete_open(start.max(self.cutoff_us(now)));
        let end = first_complete_open(end).min(now.div_euclid(MINUTE_US) * MINUTE_US);
        if start >= end {
            return Ok(());
        }
        prefix(symbol)?;
        let cutoff = self.memory_cutoff(now);
        if start < cutoff {
            self.scan_disk(symbol, start, end.min(cutoff), &mut visit)?;
        }
        let mut start = start.max(cutoff);
        if start >= end {
            return Ok(());
        }

        let cache = self.minute_cache(symbol);
        let mut cache = cache.lock().unwrap();
        cache.prune(cutoff);
        // Another reader may have advanced the memory boundary during the disk scan.
        if start < cache.cutoff {
            self.scan_disk(symbol, start, end.min(cache.cutoff), &mut visit)?;
            start = cache.cutoff;
            if start >= end {
                return Ok(());
            }
        }
        let present = cache.candles.count(start..end);
        self.inner.status.lock().unwrap().memory_candle_hits += present as u64;
        let expected = ((end - start) / MINUTE_US) as usize;
        if present < expected {
            let mut missing = (0..expected)
                .map(|index| start + index as i64 * MINUTE_US)
                .filter(|ts| !cache.candles.contains(*ts));
            if let Some(first) = missing.next() {
                if expected - present <= 64 {
                    let opens = std::iter::once(first).chain(missing).collect::<Vec<_>>();
                    self.read_minutes_locked(symbol, &opens, now, &mut cache)?;
                } else {
                    let last = missing.next_back().unwrap_or(first);
                    self.scan_disk(symbol, first, last + MINUTE_US, |bar| cache.insert(bar))?;
                }
            }
        }
        for bar in cache.candles.range(start..end) {
            visit(bar);
        }
        Ok(())
    }

    fn scan_disk(
        &self,
        symbol: &str,
        start: i64,
        end: i64,
        mut visit: impl FnMut(Kline),
    ) -> Result<()> {
        let start_key = key(symbol, start)?;
        let end_key = key(symbol, end)?;
        let handle = self
            .inner
            .db
            .db()
            .cf_handle(CANDLES_CF)
            .context("minute cache disappeared")?;
        let mut options = ReadOptions::default();
        options.set_iterate_upper_bound(end_key);
        options.fill_cache(false);
        options.set_readahead_size(256 * 1024);
        self.inner.status.lock().unwrap().disk_range_reads += 1;
        for item in self.inner.db.db().iterator_cf_opt(
            &handle,
            options,
            rocksdb::IteratorMode::From(&start_key, rocksdb::Direction::Forward),
        ) {
            let (key, value) = item?;
            let prefix_len = symbol.len() + 1;
            ensure!(key.len() == prefix_len + 8, "invalid minute cache key");
            let ts = i64::from_be_bytes(key[prefix_len..].try_into().unwrap());
            visit(Kline::decode(ts, &value)?);
        }
        Ok(())
    }
    async fn client(&self) -> Result<&Client> {
        self.inner
            .client
            .get_or_try_init(|| async {
                check_trading_ips(&self.inner.config)?;
                let mut retry = self.inner.egress_retry_at.lock().await;
                ensure!(
                    *retry <= tokio::time::Instant::now(),
                    "Kline 公网出口核验尚未通过，五分钟后重试"
                );
                *retry = tokio::time::Instant::now() + Duration::from_secs(300);
                let client = Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .local_address(
                        self.inner
                            .config
                            .local_ip
                            .context("missing Kline local_ip")?,
                    )
                    .timeout(Duration::from_secs(self.inner.config.request_timeout_secs))
                    .build()?;
                let response = client
                    .get(&self.inner.ip_check_url)
                    .send()
                    .await?
                    .error_for_status()?;
                let public: IpAddr = response
                    .text()
                    .await?
                    .trim()
                    .parse()
                    .context("invalid egress IP response")?;
                ensure!(
                    Some(public) == self.inner.config.public_ip
                        && !self.inner.config.forbidden_public_ips.contains(&public),
                    "Kline 公网出口核验失败，停止行情请求"
                );
                *retry = tokio::time::Instant::now();
                Ok(client)
            })
            .await
    }
    #[cfg(test)]
    async fn reserve_weight(&self, weight: u32) {
        loop {
            let ready = {
                let mut gate = self.inner.weight.lock().await;
                gate.reserve(
                    tokio::time::Instant::now(),
                    weight,
                    self.inner.config.weight_per_minute,
                )
            };
            match ready {
                Some(ready) => tokio::time::sleep_until(ready).await,
                None => return,
            }
        }
    }

    /// Reserve HTTP capacity and weight together. Historical requests must not
    /// occupy all HTTP permits while waiting for the next budget window: a new
    /// live minute takes priority by its candle end, with FIFO ties.
    async fn request_permit(&self, weight: u32, end: i64, okx: bool) -> RequestPermit<'_> {
        let key = (
            std::cmp::Reverse(end),
            self.inner.request_sequence.fetch_add(1, Ordering::Relaxed),
        );
        self.inner.request_queue.lock().unwrap().insert(key, okx);
        let _queued = RequestQueueGuard { store: self, key };
        loop {
            let notified = self.inner.request_ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            // Select the newest *eligible* request. Do not hold a permit
            // or spend weight while waiting for an OKX burst to expire.
            let mut wake_at = None;
            {
                let mut gate = self.inner.weight.lock().await;
                let mut burst = self.inner.okx.lock().unwrap();
                let now = tokio::time::Instant::now();
                let delayed = burst.delayed_until(now);
                if okx {
                    wake_at = delayed;
                }
                let first = self
                    .inner
                    .request_queue
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(_, is_okx)| !**is_okx || delayed.is_none())
                    .is_some_and(|(next, _)| *next == key);
                if first && let Ok(permit) = self.inner.permits.try_acquire() {
                    wake_at = gate.reserve(now, weight, self.inner.config.weight_per_minute);
                    if wake_at.is_none() {
                        if okx {
                            burst.starts.push_back(now);
                        }
                        return RequestPermit {
                            permit: Some(permit),
                            ready: &self.inner.request_ready,
                        };
                    }
                }
            }
            if let Some(wake_at) = wake_at {
                tokio::select! {
                    _ = tokio::time::sleep_until(wake_at) => {},
                    _ = &mut notified => {},
                }
            } else {
                notified.await;
            }
        }
    }
    /// Missing requested data backfills backwards in 24h blocks. A market mutex
    /// serializes overlapping misses; cached minutes are never requested again.
    async fn count_minutes(&self, symbol: &str, start: i64, end: i64) -> Result<usize> {
        let store = self.clone();
        let symbol = symbol.to_owned();
        tokio::task::spawn_blocking(move || {
            crate::analysis::run(|| {
                let mut count = 0;
                store.visit_minutes(&symbol, start, end, |_| count += 1)?;
                Ok(count)
            })
        })
        .await
        .context("minute cache read task failed")?
    }

    fn closed_range(&self, symbol: &str, start: i64, end: i64) -> Result<(i64, i64)> {
        ensure!(self.enabled(), "分钟 K 线分析未启用");
        prefix(symbol)?;
        let now = now_us();
        ensure!(
            start >= self.cutoff_us(now),
            "Kline backfill cannot exceed retention"
        );
        let start = first_complete_open(start);
        // A partial end still includes its candle open in scan(start..end).
        // Count that candle consistently so a fully cached request bypasses
        // unrelated backfills instead of expanding into another 24-hour block.
        let end = first_complete_open(end).min(now.div_euclid(MINUTE_US) * MINUTE_US);
        Ok((start, end))
    }

    pub async fn ensure_range(&self, symbol: &str, start: i64, end: i64) -> Result<()> {
        self.ensure_range_confirmation(symbol, start, end).await?;
        Ok(())
    }

    async fn ensure_range_confirmation(&self, symbol: &str, start: i64, end: i64) -> Result<bool> {
        let (start, end) = self.closed_range(symbol, start, end)?;
        if start >= end {
            return Ok(false);
        }
        // Cached queries must not wait behind a larger historical backfill.
        if self.count_minutes(symbol, start, end).await? == ((end - start) / MINUTE_US) as usize {
            self.inner.status.lock().unwrap().cache_hits += 1;
            return Ok(false);
        }
        let lock = self
            .inner
            .markets
            .lock()
            .unwrap()
            .entry(symbol.to_string())
            .or_default()
            .clone();
        let _market = lock.lock().await;
        self.inner.status.lock().unwrap().active_backfills += 1;
        let _progress = BackfillGuard(self.clone());
        // Check the requested range first: a hit must not trigger a 24h expansion.
        if self.count_minutes(symbol, start, end).await? == ((end - start) / MINUTE_US) as usize {
            self.inner.status.lock().unwrap().cache_hits += 1;
            return Ok(false);
        }
        let mut block_end = end;
        let mut confirmation_pending = false;
        while block_end > start {
            let block_start =
                first_complete_open((block_end - DAY_US).max(self.cutoff_us(now_us())));
            confirmation_pending |= self.fill_missing(symbol, block_start, block_end).await?;
            block_end = block_start;
        }
        Ok(confirmation_pending)
    }
    async fn fill_missing(&self, symbol: &str, start: i64, end: i64) -> Result<bool> {
        let store = self.clone();
        let market = symbol.to_owned();
        let existing = tokio::task::spawn_blocking(move || {
            crate::analysis::run(|| {
                let mut opens = std::collections::BTreeSet::new();
                store.visit_minutes(&market, start, end, |bar| {
                    opens.insert(bar.open_ts_us);
                })?;
                anyhow::Ok(opens)
            })
        })
        .await??;
        // Complete the latest requested marks before older holes, including
        // within each 24-hour block. This also makes a resumed warm job useful
        // immediately to live NAV while its historical range is still loading.
        let mut cursor = end;
        let mut confirmation_pending = false;
        while cursor > start {
            if existing.contains(&(cursor - MINUTE_US)) {
                cursor -= MINUTE_US;
                continue;
            }
            let last = cursor;
            cursor -= MINUTE_US;
            while cursor > start
                && (last - cursor) / MINUTE_US < PAGE_LIMIT as i64
                && !existing.contains(&(cursor - MINUTE_US))
            {
                cursor -= MINUTE_US;
            }
            let result = self.fetch_page(symbol, cursor, last).await;
            match result {
                Ok(page) => {
                    self.save_page(symbol, cursor, last, &page.candles)?;
                    confirmation_pending |= page.confirmation_pending;
                    self.inner.status.lock().unwrap().last_error = None;
                }
                Err(error) => {
                    self.inner.status.lock().unwrap().last_error = Some(error.to_string());
                    return Err(error);
                }
            }
        }
        Ok(confirmation_pending)
    }
    async fn fetch_page(&self, symbol: &str, start: i64, end: i64) -> Result<CandlePage> {
        check_trading_ips(&self.inner.config)?;
        let client = self.client().await?;
        let (venue, asset) = crate::market_data::split_cache_symbol(symbol)?;
        if venue.starts_with("okex-") {
            return self.fetch_okex_page(client, venue, asset, start, end).await;
        }
        let count = ((end - start) / MINUTE_US) as usize;
        let spot = crate::exec_routing::is_spot_target(symbol);
        let wire_symbol = if spot {
            format!("{symbol}USDT")
        } else {
            symbol.to_string()
        };
        let weight = if spot || count >= 100 { 2 } else { 1 };
        let _permit = self.request_permit(weight, end, false).await;
        self.inner.status.lock().unwrap().requests += 1;
        let response = client
            .get(if spot {
                &self.inner.spot_api_url
            } else {
                &self.inner.api_url
            })
            .query(&[
                ("symbol", wire_symbol),
                ("interval", "1m".into()),
                ("startTime", (start / 1000).to_string()),
                ("endTime", (end / 1000 - 1).to_string()),
                ("limit", count.to_string()),
            ])
            .send()
            .await?;
        if response.status() == StatusCode::TOO_MANY_REQUESTS || response.status().as_u16() == 418 {
            let seconds = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(120)
                .max(1);
            let mut gate = self.inner.weight.lock().await;
            gate.blocked_until = gate
                .blocked_until
                .max(tokio::time::Instant::now() + Duration::from_secs(seconds));
            bail!("Binance Kline 限流，{} 秒后重试", seconds);
        }
        let raw: Vec<serde_json::Value> = response.error_for_status()?.json().await?;
        let mut candles = Vec::new();
        for row in raw {
            let candle = parse_candle(&row)?;
            ensure!(
                candle.open_ts_us >= start
                    && candle.end_ts_us() <= end
                    && candle.end_ts_us() <= now_us(),
                "Binance returned a candle outside the closed requested range"
            );
            candles.push(candle);
        }
        candles.sort_by_key(|c| c.open_ts_us);
        ensure!(
            candles
                .windows(2)
                .all(|pair| pair[0].open_ts_us < pair[1].open_ts_us),
            "duplicate Binance candle"
        );
        Ok(CandlePage {
            candles,
            confirmation_pending: false,
        })
    }

    async fn fetch_okex_page(
        &self,
        client: &Client,
        venue: &str,
        symbol: &str,
        start: i64,
        end: i64,
    ) -> Result<CandlePage> {
        let inst = okex_instrument(venue, symbol)?;
        let mut candles = Vec::new();
        let mut confirmation_pending = false;
        let mut cursor = end;
        let mut retried = false;
        while cursor > start {
            let block = (cursor - 300 * MINUTE_US).max(start);
            let _permit = self.request_permit(2, cursor, true).await;
            self.inner.status.lock().unwrap().requests += 1;
            let response = client
                .get(&self.inner.okex_api_url)
                .query(&[
                    ("instId", inst.clone()),
                    ("bar", "1m".into()),
                    ("after", (cursor / 1000).to_string()),
                    ("before", (block / 1000 - 1).to_string()),
                    ("limit", "300".into()),
                ])
                .send()
                .await?;
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u32>().ok());
            let status = response.status();
            let body: serde_json::Value = if status == StatusCode::TOO_MANY_REQUESTS {
                serde_json::Value::Null
            } else {
                response.error_for_status()?.json().await?
            };
            if status == StatusCode::TOO_MANY_REQUESTS || body["code"].as_str() == Some("50011") {
                let seconds = retry_after.unwrap_or(60).max(1);
                let until = tokio::time::Instant::now() + Duration::from_secs(seconds.into());
                if retry_after.is_some() {
                    // Explicit exchange Retry-After applies to the whole egress.
                    let mut gate = self.inner.weight.lock().await;
                    gate.blocked_until = gate.blocked_until.max(until);
                } else {
                    let mut gate = self.inner.okx.lock().unwrap();
                    gate.blocked_until = gate.blocked_until.max(Some(until));
                }
                warn!(%status, seconds, retried, "OKX candle history rate limited");
                // Retry only this missing, read-only page. Dropping the permit
                // before waiting lets other markets fill their current minutes.
                ensure!(!retried, "OKX Kline rate limited");
                retried = true;
                continue;
            }
            retried = false;
            ensure!(
                body["code"].as_str() == Some("0"),
                "OKX Kline error: {}",
                body["code"]
            );
            for row in body["data"].as_array().context("missing OKX candles")? {
                let Some(candle) = parse_okex_candle(row, venue)
                    .with_context(|| format!("parse OKX {inst} minute candle"))?
                else {
                    confirmation_pending = true;
                    continue;
                };
                ensure!(
                    candle.open_ts_us >= block
                        && candle.end_ts_us() <= cursor
                        && candle.end_ts_us() <= now_us(),
                    "OKX candle outside closed requested range"
                );
                candles.push(candle);
            }
            cursor = block;
        }
        candles.sort_by_key(|c| c.open_ts_us);
        ensure!(
            candles
                .windows(2)
                .all(|p| p[0].open_ts_us < p[1].open_ts_us),
            "duplicate OKX candle"
        );
        Ok(CandlePage {
            candles,
            confirmation_pending,
        })
    }
    pub(crate) fn save_page(
        &self,
        symbol: &str,
        start: i64,
        end: i64,
        candles: &[Kline],
    ) -> Result<()> {
        let data = self
            .inner
            .db
            .db()
            .cf_handle(CANDLES_CF)
            .context("minute cache disappeared")?;
        let now = now_us();
        let cutoff = self.cutoff_us(now);
        let mut batch = WriteBatch::default();
        for candle in candles {
            candle.validate()?;
            ensure!(
                candle.open_ts_us >= start && candle.end_ts_us() <= end,
                "candle outside cache page range"
            );
            if candle.open_ts_us >= cutoff {
                batch.put_cf(&data, key(symbol, candle.open_ts_us)?, candle.encode());
            }
        }
        // Publish candles and their invalidation together, so a cache lookup
        // observes either the old data/revision or the committed replacement.
        let mut changes = self.inner.candle_changes.lock().unwrap();
        self.inner.db.db().write(batch)?;
        let cache = self.minute_cache(symbol);
        let mut cache = cache.lock().unwrap();
        let memory_cutoff = self.memory_cutoff(now);
        cache.prune(memory_cutoff);
        let cutoff = cache.cutoff;
        for candle in candles.iter().filter(|bar| bar.open_ts_us >= cutoff) {
            cache.insert(*candle);
        }
        if !candles.is_empty() {
            let revision = self.inner.candle_revision.fetch_add(1, Ordering::Release) + 1;
            changes.record(revision, Some(symbol.to_owned()), start, end);
        }
        self.inner.status.lock().unwrap().fetched_candles += candles.len() as u64;
        Ok(())
    }
    /// Retention touches only each symbol's expired key prefix. Symbols are
    /// discovered by seeking past each `[len][symbol]` prefix instead of
    /// scanning every retained minute, and only the deleted ranges are compacted.
    pub fn prune(&self) -> Result<usize> {
        let cutoff = self.cutoff_us(now_us());
        let db = self.inner.db.db();
        let handle = db
            .cf_handle(CANDLES_CF)
            .context("Kline cache disappeared")?;
        let mut expired = Vec::new();
        let mut removed = 0;
        {
            let mut cursor = db.raw_iterator_cf(&handle);
            cursor.seek_to_first();
            while cursor.valid() {
                let key = cursor.key().unwrap_or_default();
                ensure!(
                    key.len() >= 9 && key.len() == key[0] as usize + 9,
                    "invalid minute cache key"
                );
                let prefix = key[..key.len() - 8].to_vec();
                let next = prefix_successor(&prefix);
                // Candle timestamps are positive, so a symbol's expired rows are
                // exactly `[prefix + 0, prefix + cutoff)` in bytewise order. The
                // cursor already sits on this symbol's oldest row.
                let ts = i64::from_be_bytes(key[key.len() - 8..].try_into().unwrap());
                if cutoff > 0 && (0..cutoff).contains(&ts) {
                    let mut start = prefix.clone();
                    start.extend_from_slice(&0i64.to_be_bytes());
                    let mut end = prefix.clone();
                    end.extend_from_slice(&cutoff.to_be_bytes());
                    let mut options = ReadOptions::default();
                    options.set_iterate_upper_bound(end.clone());
                    options.fill_cache(false);
                    let mut rows = db.raw_iterator_cf_opt(&handle, options);
                    rows.seek(&start);
                    let mut count = 0;
                    while rows.valid() {
                        count += 1;
                        rows.next();
                    }
                    rows.status()?;
                    if count > 0 {
                        removed += count;
                        expired.push((start, end));
                    }
                }
                let Some(next) = next else { break };
                cursor.seek(&next);
            }
            cursor.status()?;
        }
        if !expired.is_empty() {
            let mut batch = WriteBatch::default();
            for (start, end) in &expired {
                batch.delete_range_cf(&handle, start, end);
            }
            db.write(batch)?;
            for (start, end) in &expired {
                db.compact_range_cf(&handle, Some(start.as_slice()), Some(end.as_slice()));
                #[cfg(test)]
                PRUNE_COMPACTIONS.with(|count| count.set(count.get() + 1));
            }
        }
        for cache in self.inner.minutes.lock().unwrap().values() {
            cache.lock().unwrap().prune(self.memory_cutoff(now_us()));
        }
        if removed > 0 {
            let mut changes = self.inner.candle_changes.lock().unwrap();
            let revision = self.inner.candle_revision.fetch_add(1, Ordering::Release) + 1;
            changes.record(revision, None, i64::MIN, cutoff);
        }
        Ok(removed)
    }
    pub fn spawn_defaults(&self) {
        self.register_memory_telemetry();
        if !self.enabled() {
            return;
        }
        let store = self.clone();
        tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(Duration::from_secs(store.inner.config.refresh_secs));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let end = now_us().div_euclid(MINUTE_US) * MINUTE_US;
                let mut jobs = tokio::task::JoinSet::new();
                for symbol in &store.inner.config.default_symbols {
                    let store = store.clone();
                    let symbol = symbol.clone();
                    jobs.spawn(async move {
                        store
                            .ensure_range(
                                &symbol,
                                (end - DAY_US).max(store.cutoff_us(now_us())),
                                end,
                            )
                            .await
                    });
                }
                while let Some(result) = jobs.join_next().await {
                    if let Err(error) = result.unwrap_or_else(|error| Err(error.into())) {
                        warn!(%error, "default Kline refresh failed");
                    }
                }
            }
        });
        let store = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(
                store.inner.config.compact_interval_secs,
            ));
            loop {
                interval.tick().await;
                let store = store.clone();
                match tokio::task::spawn_blocking(move || store.prune()).await {
                    Ok(Ok(_)) => {}
                    result => warn!(?result, "Kline retention cleanup failed"),
                }
            }
        });
    }
}

fn parse_candle(raw: &serde_json::Value) -> Result<Kline> {
    let row = raw.as_array().context("invalid Binance candle row")?;
    ensure!(row.len() >= 9, "short Binance candle row");
    let number = |index: usize| -> Result<f64> {
        row[index]
            .as_str()
            .context("invalid candle decimal")?
            .parse()
            .context("invalid candle number")
    };
    let open_ms = row[0].as_i64().context("invalid candle open time")?;
    let open_ts_us = open_ms
        .checked_mul(1000)
        .context("candle timestamp overflow")?;
    let candle = Kline {
        open_ts_us,
        open: number(1)?,
        high: number(2)?,
        low: number(3)?,
        close: number(4)?,
        base_volume: number(5)?,
        quote_volume: number(7)?,
        trades: row[8].as_u64().context("invalid trade count")?,
    };
    candle.validate()?;
    ensure!(
        row[6].as_i64() == Some(open_ms + 59_999),
        "Binance candle must span exactly one minute"
    );
    Ok(candle)
}

pub(crate) fn okex_instrument(venue: &str, symbol: &str) -> Result<String> {
    let quote = if symbol.ends_with("USDT") {
        "USDT"
    } else if symbol.ends_with("USDC") {
        "USDC"
    } else {
        "USDT"
    };
    let base = if venue == "okex-futures" {
        symbol
            .strip_suffix(quote)
            .context("OKX swap requires a linear symbol")?
    } else {
        symbol
    };
    crate::order_config::validate_exec_symbol(base).map_err(anyhow::Error::msg)?;
    ensure!(!base.is_empty(), "empty OKX base asset");
    Ok(format!(
        "{base}-{quote}{}",
        if venue == "okex-futures" { "-SWAP" } else { "" }
    ))
}

fn parse_okex_candle(raw: &serde_json::Value, venue: &str) -> Result<Option<Kline>> {
    let row = raw.as_array().context("invalid OKX candle row")?;
    ensure!(
        row.len() == 9 && matches!(row[8].as_str(), Some("0" | "1")),
        "OKX candle is malformed"
    );
    let number = |i: usize| -> Result<f64> {
        row[i]
            .as_str()
            .context("invalid OKX candle field")?
            .parse()
            .context("invalid OKX candle number")
    };
    let open_ts_us = row[0]
        .as_str()
        .context("missing OKX candle time")?
        .parse::<i64>()?
        .checked_mul(1000)
        .context("OKX candle time overflow")?;
    let candle = Kline {
        open_ts_us,
        open: number(1)?,
        high: number(2)?,
        low: number(3)?,
        close: number(4)?,
        base_volume: number(if venue == "okex-futures" { 6 } else { 5 })?,
        quote_volume: number(7)?,
        trades: 0,
    };
    candle.validate()?;
    Ok((row[8].as_str() == Some("1")).then_some(candle))
}

fn check_trading_ips(config: &KlineConfig) -> Result<()> {
    check_trading_ips_with_route(config, default_route_local_ip)
}

pub(crate) fn default_route_local_ip(unspecified: IpAddr) -> Result<IpAddr> {
    // UDP connect selects a route without sending a packet or using a trading API.
    let destination: IpAddr = if unspecified.is_ipv4() {
        "192.0.2.1".parse().unwrap()
    } else {
        "2001:db8::1".parse().unwrap()
    };
    let socket = UdpSocket::bind((unspecified, 0))?;
    socket.connect((destination, 443))?;
    let actual = socket.local_addr()?.ip();
    ensure!(
        !actual.is_unspecified(),
        "cannot resolve the trading default-route address"
    );
    Ok(actual)
}

fn check_trading_ips_with_route(
    config: &KlineConfig,
    resolve_default: impl Fn(IpAddr) -> Result<IpAddr>,
) -> Result<()> {
    let local = config.local_ip.context("missing Kline local IP")?;
    let public = config.public_ip.context("missing Kline public IP")?;
    for path in &config.trade_engine_configs {
        // Deliberately read no credential/env files and print no TOML contents.
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("read IP exclusion config {}", path.display()))?;
        let table: toml::Value = toml::from_str(&content)
            .map_err(|_| anyhow::anyhow!("invalid trade engine IP config: {}", path.display()))?;
        let mut ips = Vec::new();
        if let Some(array) = table.get("local_ips") {
            for value in array
                .as_array()
                .context("trade engine local_ips must be an array")?
            {
                ips.push(
                    value
                        .as_str()
                        .context("invalid trading IP")?
                        .trim()
                        .parse::<IpAddr>()?,
                );
            }
        }
        for field in [
            "primary_local_ip",
            "secondary_local_ip",
            "binance_um_whitelist_ip",
            "binance_um_ip_whitelist_ip",
        ] {
            if let Some(value) = table.get(field) {
                if let Some(value) = value.as_str().filter(|v| !v.trim().is_empty()) {
                    ips.push(value.trim().parse::<IpAddr>()?);
                }
            }
        }
        ensure!(
            !ips.is_empty(),
            "trade engine IP config must list trading addresses"
        );
        let uses_default_route = ips.iter().any(IpAddr::is_unspecified);
        for ip in &mut ips {
            if ip.is_unspecified() {
                *ip = resolve_default(*ip).context("resolve unbound trading egress")?;
                ensure!(
                    !ip.is_unspecified(),
                    "cannot resolve the trading default-route address"
                );
            }
        }
        if ips
            .iter()
            .any(|ip| matches!(ip, IpAddr::V4(address) if address.is_private()) || matches!(ip, IpAddr::V6(address) if address.is_unique_local() || address.is_unicast_link_local()))
            || uses_default_route
        {
            ensure!(
                !config.forbidden_public_ips.is_empty(),
                "NAT or default-route trading IPs require kline.forbidden_public_ips"
            );
        }
        ensure!(
            config.allow_trading_ip || (!ips.contains(&local) && !ips.contains(&public)),
            "Kline 出口与 trade engine 下单 IP 冲突，停止行情请求"
        );
    }
    ensure!(
        config.allow_trading_ip || !config.forbidden_public_ips.contains(&public),
        "Kline uses a trading public IP"
    );
    Ok(())
}

pub fn validate_host_configs(config: &crate::config::AppConfig) -> Result<()> {
    if !config.kline.enabled {
        return Ok(());
    }
    for source in config.sources.iter().filter(|source| source.enabled) {
        // Config path discovery is read-only and independent of Exec libraries.
        if let Some(root) = source.rocksdb_path.parent().and_then(|p| p.parent()) {
            for filename in ["trade_engine.toml", "trade engine.toml"] {
                let path = root.join(filename);
                if path.is_file() {
                    let actual = std::fs::canonicalize(&path)?;
                    ensure!(
                        config
                            .kline
                            .trade_engine_configs
                            .iter()
                            .any(|configured| std::fs::canonicalize(configured).ok().as_ref()
                                == Some(&actual)),
                        "kline.trade_engine_configs omits an enabled account's trading config: {}",
                        path.display()
                    );
                }
            }
        }
    }
    check_trading_ips(&config.kline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        extract::{Query, State},
        routing::get,
    };
    use tempfile::TempDir;

    #[derive(Clone, Default)]
    struct MockState {
        calls: Arc<Mutex<Vec<(i64, i64)>>>,
        symbols: Arc<Mutex<Vec<String>>>,
        omit: Option<i64>,
        okex_unconfirmed: Arc<Mutex<Option<i64>>>,
        okx_throttle_once: Arc<std::sync::atomic::AtomicBool>,
        stall_before: Arc<Mutex<Option<i64>>>,
        stalled: Arc<Notify>,
        release: Arc<Notify>,
    }
    async fn mock_candles(
        State(state): State<MockState>,
        Query(params): Query<BTreeMap<String, String>>,
    ) -> Json<Vec<serde_json::Value>> {
        assert_eq!(params["interval"], "1m");
        let start = params["startTime"].parse::<i64>().unwrap() * 1000;
        let end = (params["endTime"].parse::<i64>().unwrap() + 1) * 1000;
        let limit = params["limit"].parse::<usize>().unwrap();
        state.calls.lock().unwrap().push((start, end));
        state.symbols.lock().unwrap().push(params["symbol"].clone());
        let stalled = state
            .stall_before
            .lock()
            .unwrap()
            .is_some_and(|before| end <= before);
        if stalled {
            state.stalled.notify_one();
            state.release.notified().await;
        }
        let mut result = Vec::new();
        let mut ts = start;
        while ts < end && result.len() < limit {
            if Some(ts) != state.omit {
                result.push(serde_json::json!([
                    ts / 1000,
                    "100",
                    "105",
                    "99",
                    "102",
                    "2",
                    ts / 1000 + 59_999,
                    "202",
                    7,
                    "1",
                    "100",
                    "0"
                ]));
            }
            ts += MINUTE_US;
        }
        Json(result)
    }
    async fn mock_okex_candles(
        State(state): State<MockState>,
        Query(query): Query<BTreeMap<String, String>>,
    ) -> Json<serde_json::Value> {
        if state.okx_throttle_once.swap(false, Ordering::Relaxed) {
            return Json(serde_json::json!({"code":"50011","data":[]}));
        }
        assert_eq!(query["instId"], "BTC-USDT-SWAP");
        assert_eq!(query["bar"], "1m");
        let end = query["after"].parse::<i64>().unwrap() * 1000;
        let start = (query["before"].parse::<i64>().unwrap() + 1) * 1000;
        state.calls.lock().unwrap().push((start, end));
        let mut rows = Vec::new();
        let mut ts = end - MINUTE_US;
        while ts >= start {
            rows.push(serde_json::json!([
                (ts / 1000).to_string(),
                "100",
                "105",
                "99",
                "103",
                "999",
                "2",
                "202",
                if *state.okex_unconfirmed.lock().unwrap() == Some(ts) {
                    "0"
                } else {
                    "1"
                }
            ]));
            ts -= MINUTE_US;
        }
        assert!(rows.len() <= 300);
        Json(serde_json::json!({"code":"0", "data":rows}))
    }
    async fn fixture(
        omit: Option<i64>,
    ) -> (TempDir, KlineStore, MockState, tokio::task::JoinHandle<()>) {
        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("trade_engine.toml");
        std::fs::write(&config_path, "local_ips = [\"10.11.12.13\"]").unwrap();
        let config = KlineConfig {
            trade_engine_configs: vec![config_path],
            local_ip: Some("127.0.0.1".parse().unwrap()),
            public_ip: Some("198.51.100.50".parse().unwrap()),
            forbidden_public_ips: vec!["198.51.100.4".parse().unwrap()],
            weight_per_minute: 1200,
            ..Default::default()
        };
        let mut store =
            KlineStore::from_db(ManagerDb::open(&dir.path().join("db")).unwrap(), config).unwrap();
        let state = MockState {
            omit,
            ..Default::default()
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/klines", get(mock_candles))
            .route("/spot-klines", get(mock_candles))
            .route("/okex-klines", get(mock_okex_candles))
            .route("/ip", get(|| async { "198.51.100.50" }))
            .with_state(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        // The test server uses loopback. Production validation rejects loopback.
        let inner = Arc::get_mut(&mut store.inner).unwrap();
        inner.config.enabled = true;
        inner.api_url = format!("http://{address}/klines");
        inner.spot_api_url = format!("http://{address}/spot-klines");
        inner.okex_api_url = format!("http://{address}/okex-klines");
        inner.ip_check_url = format!("http://{address}/ip");
        (dir, store, state, server)
    }

    #[test]
    fn okx_burst_window_is_rolling() {
        let mut gate = OkxGate::default();
        let t = tokio::time::Instant::now();
        for i in 0..OKX_BURST {
            let now = t + Duration::from_millis(i as u64);
            assert!(gate.delayed_until(now).is_none());
            gate.starts.push_back(now);
        }
        assert_eq!(
            gate.delayed_until(t + OKX_WINDOW - Duration::from_nanos(1)),
            Some(t + OKX_WINDOW)
        );
        assert!(gate.delayed_until(t + OKX_WINDOW).is_none());
        gate.starts.push_back(t + OKX_WINDOW);
        assert_eq!(
            gate.delayed_until(t + OKX_WINDOW),
            Some(t + OKX_WINDOW + Duration::from_millis(1))
        );
    }

    #[tokio::test]
    async fn okx_cooldown_does_not_reserve_capacity_or_block_other_candles() {
        let (_dir, mut store, _state, server) = fixture(None).await;
        Arc::get_mut(&mut store.inner).unwrap().permits = Semaphore::new(1);
        store.inner.okx.lock().unwrap().blocked_until =
            Some(tokio::time::Instant::now() + Duration::from_secs(60));
        let queued = store.clone();
        let job = tokio::spawn(async move {
            let _permit = queued.request_permit(2, 20, true).await;
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while store.inner.request_queue.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
            let _permit = store.request_permit(1, 10, false).await;
        })
        .await
        .unwrap();
        assert_eq!(store.inner.weight.lock().await.used, 1);
        assert!(!job.is_finished());
        job.abort();
        let _ = job.await;
        assert!(store.inner.request_queue.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn okx_throttle_retries_only_the_missing_page_and_allows_binance() {
        let (_dir, store, state, server) = fixture(None).await;
        state.okx_throttle_once.store(true, Ordering::Relaxed);
        let end = now_us().div_euclid(MINUTE_US) * MINUTE_US;
        let start = end - MINUTE_US;
        let later = store.clone();
        let fetch =
            tokio::spawn(async move { later.fetch_page("okex-futures:BTCUSDT", start, end).await });
        tokio::time::timeout(Duration::from_secs(3), async {
            while store.inner.okx.lock().unwrap().blocked_until.is_none() {
                tokio::task::yield_now().await;
            }
            assert!(!fetch.is_finished());
            assert_eq!(
                store
                    .fetch_page("BTCUSDT", start, end)
                    .await
                    .unwrap()
                    .candles
                    .len(),
                1
            );
            assert_eq!(store.status().requests, 2);
            store.inner.okx.lock().unwrap().blocked_until = None;
            store.inner.request_ready.notify_waiters();
            let page = fetch.await.unwrap().unwrap();
            assert_eq!(page.candles.len(), 1);
            assert_eq!(store.status().requests, 3);
            assert_eq!(store.inner.weight.lock().await.used, 5);
        })
        .await
        .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn okex_history_paginates_in_base_units_and_does_not_reuse_binance_prices() {
        let (_dir, store, _state, server) = fixture(None).await;
        let end = now_us().div_euclid(MINUTE_US) * MINUTE_US;
        let start = end - 499 * MINUTE_US;
        store
            .ensure_range("okex-futures:BTCUSDT", start, end)
            .await
            .unwrap();
        assert_eq!(
            store
                .scan("okex-futures:BTCUSDT", start, end)
                .unwrap()
                .len(),
            499
        );
        let bar = store.get("okex-futures:BTCUSDT", start).unwrap().unwrap();
        assert_eq!(bar.close, 103.0);
        assert_eq!(bar.base_volume, 2.0);
        assert_eq!(bar.vwap(), Some(101.0));
        assert!(store.get("BTCUSDT", start).unwrap().is_none());
        store
            .ensure_range("BTCUSDT", start, start + MINUTE_US)
            .await
            .unwrap();
        assert_eq!(store.get("BTCUSDT", start).unwrap().unwrap().close, 102.0);
        let requests = store.status().requests;
        store
            .ensure_range("okex-futures:BTCUSDT", start, end)
            .await
            .unwrap();
        assert_eq!(store.status().requests, requests);
        assert!(
            parse_okex_candle(
                &serde_json::json!(["60000", "100", "105", "99", "103", "999", "2", "202", "0"]),
                "okex-futures"
            )
            .unwrap()
            .is_none()
        );
        let spot = parse_okex_candle(
            &serde_json::json!(["60000", "100", "105", "99", "103", "3", "303", "303", "1"]),
            "okex-margin",
        )
        .unwrap()
        .unwrap();
        assert_eq!(spot.base_volume, 3.0);
        assert_eq!(spot.vwap(), Some(101.0));
        server.abort();
    }

    #[tokio::test]
    async fn okex_unconfirmed_minute_keeps_confirmed_cache_and_retries_only_the_gap() {
        let (_dir, store, state, server) = fixture(None).await;
        let end = now_us().div_euclid(MINUTE_US) * MINUTE_US;
        let start = end - 5 * MINUTE_US;
        let pending = end - 2 * MINUTE_US;
        *state.okex_unconfirmed.lock().unwrap() = Some(pending);
        let ranges = BTreeMap::from([("okex-futures:BTCUSDT".into(), (start, end))]);
        let warm = warm_ranges(&store, ranges.clone()).await;
        assert!(warm.pending && warm.errors.is_empty());
        assert!(
            store
                .get("okex-futures:BTCUSDT", pending)
                .unwrap()
                .is_none()
        );
        for ts in [pending - MINUTE_US, pending + MINUTE_US] {
            assert_eq!(
                store
                    .get("okex-futures:BTCUSDT", ts)
                    .unwrap()
                    .unwrap()
                    .close,
                103.0
            );
        }
        assert!(store.status().last_error.is_none());

        let calls = state.calls.lock().unwrap().len();
        *state.okex_unconfirmed.lock().unwrap() = None;
        let warm = warm_ranges(&store, ranges).await;
        assert!(!warm.pending && warm.errors.is_empty());
        assert_eq!(
            store
                .get("okex-futures:BTCUSDT", pending)
                .unwrap()
                .unwrap()
                .close,
            103.0
        );
        assert_eq!(
            &state.calls.lock().unwrap()[calls..],
            &[(pending, pending + MINUTE_US)]
        );
        server.abort();
    }

    #[test]
    fn malformed_okex_candles_are_not_pending_confirmations() {
        let valid = serde_json::json!(["60000", "100", "105", "99", "103", "999", "2", "202", "1"]);
        let mut short = valid.clone();
        short.as_array_mut().unwrap().pop();
        assert!(parse_okex_candle(&short, "okex-futures").is_err());
        let mut invalid_confirmation = valid.clone();
        invalid_confirmation[8] = "2".into();
        assert!(parse_okex_candle(&invalid_confirmation, "okex-futures").is_err());
        let mut invalid_pending = valid;
        invalid_pending[8] = "0".into();
        invalid_pending[4] = "bad".into();
        assert!(parse_okex_candle(&invalid_pending, "okex-futures").is_err());
    }
    #[tokio::test]
    async fn cash_candle_cache_is_separate_from_same_pair_perpetuals() {
        let (_dir, store, state, server) = fixture(None).await;
        let end = now_us().div_euclid(MINUTE_US) * MINUTE_US;
        let start = end - 5 * MINUTE_US;
        store.ensure_range("BTC", start, end).await.unwrap();
        assert!(store.get("BTC", start).unwrap().is_some());
        assert!(store.get("BTCUSDT", start).unwrap().is_none());
        assert!(
            state
                .symbols
                .lock()
                .unwrap()
                .iter()
                .all(|symbol| symbol == "BTCUSDT")
        );
        let cash_requests = state.calls.lock().unwrap().len();
        assert!(cash_requests > 0);
        store.ensure_range("BTCUSDT", start, end).await.unwrap();
        let all_requests = state.calls.lock().unwrap().len();
        assert!(all_requests > cash_requests);
        store.ensure_range("BTC", start, end).await.unwrap();
        assert_eq!(state.calls.lock().unwrap().len(), all_requests);
        server.abort();
    }

    fn candle(open_ts_us: i64) -> Kline {
        Kline {
            open_ts_us,
            open: 100.0,
            high: 105.0,
            low: 99.0,
            close: 102.0,
            base_volume: 2.0,
            quote_volume: 202.0,
            trades: 7,
        }
    }

    #[test]
    fn request_weight_allows_a_burst_but_never_exceeds_a_rolling_minute() {
        let now = tokio::time::Instant::now();
        let mut gate = WeightGate {
            reservations: VecDeque::new(),
            used: 0,
            blocked_until: now,
        };
        for _ in 0..120 {
            assert_eq!(gate.reserve(now, 1, 120), None);
        }
        let release = now + Duration::from_secs(60);
        assert_eq!(gate.reserve(now, 1, 120), Some(release));
        assert_eq!(
            gate.reserve(release - Duration::from_nanos(1), 2, 120),
            Some(release)
        );
        assert_eq!(gate.used, 120, "waiting must not spend weight");
        assert_eq!(gate.reserve(release, 2, 120), None);
        assert_eq!(gate.used, 2);
        assert_eq!(gate.reservations.len(), 1);
    }

    #[test]
    fn weighted_requests_wait_until_enough_of_the_window_expires() {
        let now = tokio::time::Instant::now();
        let mut gate = WeightGate {
            reservations: VecDeque::new(),
            used: 0,
            blocked_until: now,
        };
        assert_eq!(gate.reserve(now, 2, 6), None);
        assert_eq!(gate.reserve(now + Duration::from_secs(10), 1, 6), None);
        assert_eq!(gate.reserve(now + Duration::from_secs(20), 3, 6), None);
        assert_eq!(
            gate.reserve(now + Duration::from_secs(30), 3, 6),
            Some(now + Duration::from_secs(70))
        );
        assert_eq!(
            gate.reserve(now + Duration::from_secs(60), 3, 6),
            Some(now + Duration::from_secs(70))
        );
        assert_eq!(gate.reserve(now + Duration::from_secs(70), 3, 6), None);
        assert_eq!(gate.used, 6);
        gate.blocked_until = now + Duration::from_secs(150);
        assert_eq!(
            gate.reserve(now + Duration::from_secs(140), 1, 6),
            Some(now + Duration::from_secs(150))
        );
        assert_eq!(gate.used, 0);
        assert_eq!(gate.reserve(now + Duration::from_secs(150), 1, 6), None);
    }

    #[tokio::test]
    async fn fresh_multi_symbol_queries_do_not_serialize_unused_request_budget() {
        let (_dir, mut store, _state, server) = fixture(None).await;
        Arc::get_mut(&mut store.inner)
            .unwrap()
            .config
            .weight_per_minute = 120;
        let mut jobs = tokio::task::JoinSet::new();
        for _ in 0..83 {
            let store = store.clone();
            jobs.spawn(async move { store.reserve_weight(1).await });
        }
        tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(result) = jobs.join_next().await {
                result.unwrap();
            }
        })
        .await
        .expect("83 requests within budget must not be spread over 41 seconds");
        assert_eq!(store.inner.weight.lock().await.used, 83);
        server.abort();
    }

    #[test]
    fn sparse_minutes_use_one_deduplicated_batch_and_cache_repair_is_visible() {
        let dir = TempDir::new().unwrap();
        let db = ManagerDb::open(dir.path()).unwrap();
        let start = first_complete_open(now_us() - DAY_US);
        let store = KlineStore::from_db(db.clone(), Default::default()).unwrap();
        let handle = db.db().cf_handle(CANDLES_CF).unwrap();
        for index in [0, 2, 3, 4] {
            let row = candle(start + index * MINUTE_US);
            db.db()
                .put_cf(
                    &handle,
                    key("BTCUSDT", row.open_ts_us).unwrap(),
                    row.encode(),
                )
                .unwrap();
        }
        let opens = [start, start + 2 * MINUTE_US, start, start + MINUTE_US];
        let rows = store.read_minutes("BTCUSDT", &opens).unwrap();
        assert_eq!(rows[0], rows[2]);
        assert!(rows[3].is_none());
        assert_eq!(store.status().disk_batch_reads, 1);
        store.read_minutes("BTCUSDT", &opens[..3]).unwrap();
        assert_eq!(store.status().disk_batch_reads, 1);
        assert!(
            store
                .window_prices("BTCUSDT", start, ExecutionModel::Twap5m)
                .unwrap()
                .is_none()
        );
        let repaired = candle(start + MINUTE_US);
        store
            .save_page("BTCUSDT", start, start + 5 * MINUTE_US, &[repaired])
            .unwrap();
        let first = store
            .window_prices("BTCUSDT", start, ExecutionModel::Twap5m)
            .unwrap()
            .unwrap();
        assert_eq!(
            store
                .window_prices("BTCUSDT", start, ExecutionModel::Twap5m)
                .unwrap(),
            Some(first.clone())
        );
        assert_eq!(store.status().pricing_cache_hits, 1);
        let mut corrected = candle(start);
        corrected.base_volume = 0.0;
        corrected.quote_volume = 0.0;
        store
            .save_page("BTCUSDT", start, start + 5 * MINUTE_US, &[corrected])
            .unwrap();
        let changed = store
            .window_prices("BTCUSDT", start, ExecutionModel::Twap5m)
            .unwrap()
            .unwrap();
        assert_eq!(changed.zero_volume_skipped_sample_count, 1);
        assert_ne!(changed, first);
    }

    #[test]
    fn packed_candles_match_ordered_map_across_gaps_corrections_and_pruning() {
        let mut packed = HotCandles::default();
        let mut reference = BTreeMap::new();
        // A dense block, sparse blocks, and both ends of each 64-minute block.
        for index in (0..257).map(|n| (n * 79) % 257) {
            let minute = 64 + index;
            if minute >= 128 && minute % 7 != 0 && !matches!(minute % 64, 0 | 63) {
                continue;
            }
            let ts = minute * MINUTE_US;
            let mut bar = candle(ts);
            bar.trades = (1_u64 << 54) + minute as u64;
            bar.quote_volume += minute as f64 / 17.0;
            assert_eq!(packed.insert(bar), reference.insert(ts, bar));
            if minute % 5 == 0 {
                bar.base_volume += 0.000000123456789;
                assert_eq!(packed.insert(bar), reference.insert(ts, bar));
            }
        }
        for cutoff in [
            0,
            64 * MINUTE_US,
            77 * MINUTE_US + 1,
            190 * MINUTE_US,
            321 * MINUTE_US,
        ] {
            packed.prune_before(cutoff);
            reference.retain(|&ts, _| ts >= cutoff);
            for minute in 63..=321 {
                let start = minute * MINUTE_US;
                assert_eq!(packed.get(start), reference.get(&start).copied());
                assert_eq!(packed.get(start + 1), None);
                for range in [
                    start..start,
                    start + 1..start + 1 + 65 * MINUTE_US,
                    start..start + MINUTE_US,
                ] {
                    let expected = reference
                        .range(range.clone())
                        .map(|(_, &bar)| bar)
                        .collect::<Vec<_>>();
                    assert_eq!(packed.count(range.clone()), expected.len());
                    assert_eq!(packed.range(range).collect::<Vec<_>>(), expected);
                }
            }
        }
    }

    #[test]
    #[ignore = "one million hot candles and derived schedules; run alone on Linux"]
    fn resident_kline_week_benchmark() {
        let dir = TempDir::new().unwrap();
        let store =
            KlineStore::from_db(ManagerDb::open(dir.path()).unwrap(), Default::default()).unwrap();
        let end = now_us().div_euclid(MINUTE_US) * MINUTE_US;
        let start = end - 7 * DAY_US;
        let markets = (0..100)
            .map(|i| format!("ASSET{i}USDT"))
            .collect::<Vec<_>>();
        let before = crate::analysis::test_anon_kib();
        for symbol in &markets {
            let cache = store.minute_cache(symbol);
            let mut cache = cache.lock().unwrap();
            for open in (start..end).step_by(MINUTE_US as usize) {
                cache.insert(candle(open));
            }
        }
        let candles = crate::analysis::test_anon_kib() - before;
        for symbol in &markets {
            for open in (start..end - 4 * MINUTE_US).step_by(10 * MINUTE_US as usize) {
                assert_eq!(
                    store
                        .shared_window_prices(symbol, open, ExecutionModel::Twap5m)
                        .unwrap()
                        .unwrap()
                        .average(),
                    101.0
                );
            }
        }
        let total = crate::analysis::test_anon_kib() - before;
        let began = std::time::Instant::now();
        let mut seen = 0_u64;
        for symbol in &markets {
            store
                .visit_minutes(symbol, start, end, |bar| {
                    seen += 1;
                    assert_eq!(bar, candle(bar.open_ts_us));
                })
                .unwrap();
        }
        assert_eq!(seen, 1_008_000);
        assert_eq!(store.status().disk_range_reads, 0);
        println!(
            "candles={seen} schedules=100800 candle_growth_kib={candles} combined_growth_kib={total} scan_ms={}",
            began.elapsed().as_millis()
        );
    }

    #[test]
    fn historical_minutes_and_cross_boundary_schedules_remain_disk_only() {
        let dir = TempDir::new().unwrap();
        let store =
            KlineStore::from_db(ManagerDb::open(dir.path()).unwrap(), Default::default()).unwrap();
        let cutoff = store.memory_cutoff(now_us());
        let start = cutoff - 3 * MINUTE_US;
        let rows = (0..10)
            .map(|i| candle(start + i * MINUTE_US))
            .collect::<Vec<_>>();
        let symbol = "BTCUSDT";
        let end = rows.last().unwrap().end_ts_us();
        store.save_page(symbol, start, end, &rows).unwrap();
        let cold = rows[0];
        let hot = rows[8];
        assert_eq!(store.scan(symbol, start, end - 1).unwrap(), rows);
        assert_eq!(
            store
                .read_minutes(symbol, &[hot.open_ts_us, start, start, start - MINUTE_US])
                .unwrap(),
            [Some(hot), Some(cold), Some(cold), None]
        );
        let price = |ts| {
            store
                .shared_window_prices(symbol, ts, ExecutionModel::Twap5m)
                .unwrap()
                .unwrap()
        };
        let crossing = price(start);
        let recent = price(rows[5].open_ts_us);
        assert!(Arc::ptr_eq(&recent, &price(rows[5].open_ts_us)));

        let mut corrected = cold;
        corrected.quote_volume += 5.0;
        store
            .save_page(symbol, start, cold.end_ts_us(), &[corrected])
            .unwrap();
        assert_ne!(price(start).average(), crossing.average());
        assert_eq!(
            store.scan(symbol, start, cold.end_ts_us()).unwrap(),
            [corrected]
        );
        let cache = store.minute_cache(symbol);
        let cache = cache.lock().unwrap();
        assert_eq!(cache.candles.count(i64::MIN..cutoff), 0);
        assert_eq!(cache.prices.len(), 1);
        assert!(
            cache
                .prices
                .contains_key(&(rows[5].open_ts_us, ExecutionModel::Twap5m))
        );
    }

    #[test]
    fn strategy_twap_shares_only_matching_priced_prefixes_and_invalidates_corrections() {
        let dir = TempDir::new().unwrap();
        let store =
            KlineStore::from_db(ManagerDb::open(dir.path()).unwrap(), Default::default()).unwrap();
        let start = first_complete_open(now_us() - DAY_US);
        let symbol = "BTCUSDT";
        let bars: Vec<_> = (0..60).map(|i| candle(start + i * MINUTE_US)).collect();
        store
            .save_page(symbol, start, start + 60 * MINUTE_US, &bars)
            .unwrap();
        let price = |n, k| {
            store
                .window_or_prefix(
                    symbol,
                    start,
                    ExecutionModel::StrategyTwap(n),
                    start + k * MINUTE_US,
                    true,
                )
                .unwrap()
                .unwrap()
        };
        let first = price(60, 58);
        assert!(Arc::ptr_eq(&first, &price(60, 58)));
        assert!(Arc::ptr_eq(&first, &price(90, 58)));
        let next = price(60, 59);
        assert_eq!(next.minutes(), 59);
        assert!(!Arc::ptr_eq(&first, &next));
        assert_eq!(
            store.minute_cache(symbol).lock().unwrap().provisional.len(),
            1
        );
        let mut correction = bars[58];
        correction.quote_volume += 1.;
        store
            .save_page(
                symbol,
                correction.open_ts_us,
                correction.end_ts_us(),
                &[correction],
            )
            .unwrap();
        let fixed = price(60, 59);
        assert_ne!(next.price(58), fixed.price(58));
        assert!(Arc::ptr_eq(&fixed, &price(60, 59)));
        let full = price(60, 60);
        assert_eq!(full.minutes(), 60);
        assert!(
            store
                .minute_cache(symbol)
                .lock()
                .unwrap()
                .provisional
                .is_empty()
        );
        assert_eq!(price(60, 59).minutes(), 59);
    }

    #[test]
    fn dense_ranges_scan_once_and_later_queries_reuse_memory() {
        let dir = TempDir::new().unwrap();
        let db = ManagerDb::open(dir.path()).unwrap();
        let store = KlineStore::from_db(db.clone(), Default::default()).unwrap();
        let start = first_complete_open(now_us() - DAY_US);
        let handle = db.db().cf_handle(CANDLES_CF).unwrap();
        for index in 0..120 {
            let row = candle(start + index * MINUTE_US);
            db.db()
                .put_cf(
                    &handle,
                    key("BTCUSDT", row.open_ts_us).unwrap(),
                    row.encode(),
                )
                .unwrap();
        }
        assert_eq!(
            store
                .scan("BTCUSDT", start, start + 120 * MINUTE_US)
                .unwrap()
                .len(),
            120
        );
        assert_eq!(store.status().disk_range_reads, 1);
        assert_eq!(
            store
                .scan("BTCUSDT", start + MINUTE_US, start + 119 * MINUTE_US)
                .unwrap()
                .len(),
            118
        );
        assert_eq!(store.status().disk_range_reads, 1);
        assert_eq!(store.status().disk_batch_reads, 0);
    }
    #[test]
    fn vwap_uses_quote_over_base_not_ohlc_average_and_zero_volume_has_no_price() {
        let mut row = candle(first_complete_open(now_us() - DAY_US));
        assert_eq!(row.vwap(), Some(101.0));
        assert_eq!(Kline::decode(row.open_ts_us, &row.encode()).unwrap(), row);
        row.base_volume = 0.0;
        row.quote_volume = 0.0;
        assert_eq!(row.vwap(), None);
        row.quote_volume = 1.0;
        assert_eq!(row.vwap(), None);
    }
    #[test]
    fn signal_schedule_excludes_the_partial_arrival_minute() {
        assert_eq!(first_complete_open(120 * MINUTE_US), 120 * MINUTE_US);
        assert_eq!(first_complete_open(120 * MINUTE_US + 1), 121 * MINUTE_US);
        assert_eq!(first_complete_open(121 * MINUTE_US - 1), 121 * MINUTE_US);
    }
    #[test]
    fn rejects_trading_binding_and_public_ip_conflicts() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("trade_engine.toml");
        std::fs::write(
            &path,
            "local_ips = [\"10.1.1.1\"]\nbinance_um_whitelist_ip = \"10.1.1.2\"",
        )
        .unwrap();
        let mut config = KlineConfig {
            local_ip: Some("10.1.1.2".parse().unwrap()),
            public_ip: Some("198.51.100.4".parse().unwrap()),
            trade_engine_configs: vec![path],
            forbidden_public_ips: vec!["198.51.100.99".parse().unwrap()],
            ..Default::default()
        };
        assert!(check_trading_ips(&config).is_err());
        config.allow_trading_ip = true;
        assert!(check_trading_ips(&config).is_ok());
        config.allow_trading_ip = false;
        config.local_ip = Some("10.1.1.3".parse().unwrap());
        assert!(check_trading_ips(&config).is_ok());
        config.forbidden_public_ips.push(config.public_ip.unwrap());
        assert!(check_trading_ips(&config).is_err());
        config.allow_trading_ip = true;
        assert!(check_trading_ips(&config).is_ok());
    }
    #[test]
    fn unbound_trading_ips_exclude_the_resolved_route_and_require_public_exclusions() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("trade_engine.toml");
        std::fs::write(&path, "local_ips = [\"0.0.0.0\", \"0.0.0.0\"]").unwrap();
        let mut config = KlineConfig {
            local_ip: Some("10.1.1.2".parse().unwrap()),
            public_ip: Some("198.51.100.4".parse().unwrap()),
            trade_engine_configs: vec![path],
            forbidden_public_ips: vec!["198.51.100.99".parse().unwrap()],
            ..Default::default()
        };
        let route = |_: IpAddr| Ok("10.1.1.1".parse::<IpAddr>().unwrap());
        assert!(check_trading_ips_with_route(&config, route).is_ok());
        config.local_ip = Some("10.1.1.1".parse().unwrap());
        assert!(check_trading_ips_with_route(&config, route).is_err());
        config.local_ip = Some("10.1.1.2".parse().unwrap());
        config.forbidden_public_ips.clear();
        assert!(check_trading_ips_with_route(&config, route).is_err());
        config.forbidden_public_ips.push(config.public_ip.unwrap());
        assert!(check_trading_ips_with_route(&config, route).is_err());
        assert!(check_trading_ips_with_route(&config, |_| bail!("no route")).is_err());
    }
    #[tokio::test]
    async fn cached_minutes_do_not_wait_for_a_different_range_backfill() {
        let (_dir, store, state, server) = fixture(None).await;
        let end = now_us().div_euclid(MINUTE_US) * MINUTE_US - MINUTE_US;
        let start = end - MINUTE_US;
        store
            .save_page("ETHUSDT", start, end, &[candle(start)])
            .unwrap();
        let lock = store
            .inner
            .markets
            .lock()
            .unwrap()
            .entry("ETHUSDT".into())
            .or_default()
            .clone();
        let _backfill = lock.lock().await;
        for requested_end in [end, end - 1, end - MINUTE_US / 2] {
            tokio::time::timeout(
                Duration::from_millis(100),
                store.ensure_range("ETHUSDT", start, requested_end),
            )
            .await
            .expect("cached range blocked behind an unrelated backfill")
            .unwrap();
        }
        assert!(state.calls.lock().unwrap().is_empty());
        assert_eq!(store.status().cache_hits, 3);
        server.abort();
    }

    #[tokio::test]
    async fn warm_retries_share_one_worker_and_merge_the_latest_range() {
        let end = now_us().div_euclid(MINUTE_US) * MINUTE_US - MINUTE_US;
        let missing = end - 2 * MINUTE_US;
        let (_dir, store, state, server) = fixture(Some(missing)).await;
        let lock = store
            .inner
            .markets
            .lock()
            .unwrap()
            .entry("ETHUSDT".into())
            .or_default()
            .clone();
        let held = lock.lock().await;
        let mut waiters = Vec::new();
        for offset in (0..100).rev() {
            waiters.push(store.warm_symbol(
                "ETHUSDT".into(),
                (end - 120 * MINUTE_US, end - offset * MINUTE_US),
            ));
        }
        // All retries register before the blocked worker makes any HTTP calls.
        assert_eq!(store.inner.warming.lock().unwrap().len(), 1);
        drop(held);
        for waiter in waiters {
            tokio::time::timeout(Duration::from_secs(5), wait_for_warm(waiter))
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(
            state.calls.lock().unwrap().len(),
            3,
            "retries must not queue additional passes over an omitted minute"
        );
        assert!(store.get("ETHUSDT", end - MINUTE_US).unwrap().is_some());
        assert!(store.get("ETHUSDT", missing).unwrap().is_none());
        assert!(store.inner.warming.lock().unwrap().is_empty());
        // Missing data is not negatively cached: a genuinely later query retries it.
        wait_for_warm(store.warm_symbol("ETHUSDT".into(), (end - 120 * MINUTE_US, end)))
            .await
            .unwrap();
        assert_eq!(state.calls.lock().unwrap().len(), 4);
        server.abort();
    }

    #[tokio::test]
    async fn cancelled_warm_waiter_does_not_cancel_backfill_or_block_cached_queries() {
        let (_dir, store, state, server) = fixture(None).await;
        let end = now_us().div_euclid(MINUTE_US) * MINUTE_US - MINUTE_US;
        store
            .save_page("ETHUSDT", end - MINUTE_US, end, &[candle(end - MINUTE_US)])
            .unwrap();
        let lock = store
            .inner
            .markets
            .lock()
            .unwrap()
            .entry("ETHUSDT".into())
            .or_default()
            .clone();
        let held = lock.lock().await;
        let backfill_end = end - DAY_US;
        let ranges = BTreeMap::from([("ETHUSDT".into(), (backfill_end - MINUTE_US, backfill_end))]);
        // Cancels the HTTP-side wait, while leaving its shared worker running.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), warm_ranges(&store, ranges))
                .await
                .is_err()
        );
        assert_eq!(store.inner.warming.lock().unwrap().len(), 1);
        let cached = tokio::time::timeout(
            Duration::from_millis(100),
            warm_ranges(
                &store,
                BTreeMap::from([("ETHUSDT".into(), (end - MINUTE_US, end - 1))]),
            ),
        )
        .await
        .expect("cached warm waited behind historical backfill");
        assert!(!cached.pending && cached.errors.is_empty());
        assert!(state.calls.lock().unwrap().is_empty());
        // A new request extends the already-running job, including when its
        // original requested range was captured before the mutex became ready.
        let waiter = store.warm_symbol("ETHUSDT".into(), (end - 2 * MINUTE_US, end));
        drop(held);
        tokio::time::timeout(Duration::from_secs(5), wait_for_warm(waiter))
            .await
            .unwrap()
            .unwrap();
        assert!(
            store
                .get("ETHUSDT", backfill_end - MINUTE_US)
                .unwrap()
                .is_some()
        );
        assert!(store.get("ETHUSDT", end - 2 * MINUTE_US).unwrap().is_some());
        assert!(store.inner.warming.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn failed_warm_worker_is_removed_so_later_queries_can_retry() {
        let (_dir, store, _state, server) = fixture(None).await;
        let end = now_us().div_euclid(MINUTE_US) * MINUTE_US;
        let expired = end - 31 * DAY_US;
        let result = wait_for_warm(store.warm_symbol("ETHUSDT".into(), (expired, end))).await;
        assert!(result.is_err());
        assert!(store.inner.warming.lock().unwrap().is_empty());
        wait_for_warm(store.warm_symbol("ETHUSDT".into(), (end - MINUTE_US, end)))
            .await
            .unwrap();
        assert!(store.get("ETHUSDT", end - MINUTE_US).unwrap().is_some());
        server.abort();
    }

    #[tokio::test]
    async fn newest_minute_preempts_a_stalled_historical_pass() {
        let (_dir, mut store, state, server) = fixture(None).await;
        Arc::get_mut(&mut store.inner).unwrap().permits = Semaphore::new(1);
        let end = now_us().div_euclid(MINUTE_US) * MINUTE_US - 2 * MINUTE_US;
        *state.stall_before.lock().unwrap() = Some(end - PAGE_LIMIT as i64 * MINUTE_US);
        let old = store.warm_symbol("ETHUSDT".into(), (end - DAY_US, end));
        tokio::time::timeout(Duration::from_secs(5), state.stalled.notified())
            .await
            .unwrap();
        assert!(store.get("ETHUSDT", end - MINUTE_US).unwrap().is_some());
        let calls_before = state.calls.lock().unwrap().len();
        let latest = store.warm_symbol("ETHUSDT".into(), (end, end + MINUTE_US));
        tokio::time::timeout(Duration::from_secs(5), async {
            while store.get("ETHUSDT", end).unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("latest minute waited behind stalled historical fetch");
        assert_eq!(
            state.calls.lock().unwrap()[calls_before],
            (end, end + MINUTE_US)
        );
        assert_eq!(store.inner.warming.lock().unwrap().len(), 1);
        *state.stall_before.lock().unwrap() = None;
        state.release.notify_waiters();
        tokio::time::timeout(Duration::from_secs(5), wait_for_warm(latest))
            .await
            .unwrap()
            .unwrap();
        wait_for_warm(old).await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn http_capacity_prefers_latest_minutes_and_spends_no_weight_while_queued() {
        let (_dir, mut store, _state, server) = fixture(None).await;
        Arc::get_mut(&mut store.inner).unwrap().permits = Semaphore::new(1);
        let held = store.inner.permits.acquire().await.unwrap();
        let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
        let mut jobs = tokio::task::JoinSet::new();
        for end in [10, 20, 30] {
            let store = store.clone();
            let sender = sender.clone();
            jobs.spawn(async move {
                let _permit = store.request_permit(1, end, false).await;
                sender.send(end).unwrap();
            });
        }
        tokio::time::timeout(Duration::from_secs(1), async {
            while store.inner.request_queue.lock().unwrap().len() < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(store.inner.weight.lock().await.used, 0);
        drop(held);
        // The test held a raw permit; production RequestPermit does this on drop.
        store.inner.request_ready.notify_waiters();
        for expected in [30, 20, 10] {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), received.recv())
                    .await
                    .unwrap(),
                Some(expected)
            );
        }
        while let Some(result) = jobs.join_next().await {
            result.unwrap();
        }
        assert!(store.inner.request_queue.lock().unwrap().is_empty());
        assert_eq!(store.inner.weight.lock().await.used, 3);
        server.abort();
    }
    #[tokio::test]
    async fn unicode_symbol_backfill_is_24h_and_concurrent_queries_or_restart_do_not_refetch() {
        let (dir, store, state, server) = fixture(None).await;
        let end = now_us().div_euclid(MINUTE_US) * MINUTE_US - MINUTE_US;
        let start = end - 10 * MINUTE_US;
        let symbol = "龙虾USDT";
        let (a, b, c) = tokio::join!(
            store.ensure_range(symbol, start, end),
            store.ensure_range(symbol, start, end),
            store.ensure_range(symbol, start, end)
        );
        a.unwrap();
        b.unwrap();
        c.unwrap();
        assert_eq!(state.calls.lock().unwrap().len(), 3);
        assert!(
            state
                .symbols
                .lock()
                .unwrap()
                .iter()
                .all(|value| value == symbol)
        );
        assert_eq!(store.scan(symbol, end - DAY_US, end).unwrap().len(), 1440);
        let handle = store.inner.db.db().cf_handle(CANDLES_CF).unwrap();
        store
            .inner
            .db
            .db()
            .delete_cf(&handle, key(symbol, start).unwrap())
            .unwrap();
        // Simulate a durable gap after the decoded symbol cache is evicted.
        // Production writes/prunes keep both layers coherent; direct DB edits do not.
        store.inner.minutes.lock().unwrap().remove(symbol);
        store.ensure_range(symbol, start, end).await.unwrap();
        assert_eq!(
            *state.calls.lock().unwrap().last().unwrap(),
            (start, start + MINUTE_US)
        );
        assert_eq!(state.calls.lock().unwrap().len(), 4);
        // Reopen the durable cache with networking disabled: all prices survive.
        drop(handle);
        drop(store);
        let config = KlineConfig::default();
        let reopened =
            KlineStore::from_db(ManagerDb::open(&dir.path().join("db")).unwrap(), config).unwrap();
        assert_eq!(reopened.scan(symbol, start, end).unwrap().len(), 10);
        assert_eq!(state.calls.lock().unwrap().len(), 4);
        server.abort();
    }
    #[tokio::test]
    async fn empty_minutes_stay_missing_and_later_queries_only_retry_the_gap() {
        let end = now_us().div_euclid(MINUTE_US) * MINUTE_US - MINUTE_US;
        let missing = end - 2 * MINUTE_US;
        let (_dir, store, state, server) = fixture(Some(missing)).await;
        store
            .ensure_range("ETHUSDT", end - 5 * MINUTE_US, end)
            .await
            .unwrap();
        assert!(store.get("ETHUSDT", missing).unwrap().is_none());
        let before = state.calls.lock().unwrap().len();
        store
            .ensure_range("ETHUSDT", end - 5 * MINUTE_US, end)
            .await
            .unwrap();
        assert_eq!(state.calls.lock().unwrap().len(), before + 1);
        assert_eq!(
            *state.calls.lock().unwrap().last().unwrap(),
            (missing, missing + MINUTE_US)
        );
        assert!(store.get("ETHUSDT", missing).unwrap().is_none());
        assert_eq!(
            store
                .scan("ETHUSDT", end - 5 * MINUTE_US, end)
                .unwrap()
                .len(),
            4
        );
        server.abort();
    }
    #[test]
    fn retention_only_deletes_kline_data_and_rejects_old_or_future_queries() {
        let dir = TempDir::new().unwrap();
        let db = ManagerDb::open(dir.path()).unwrap();
        let store = KlineStore::from_db(db.clone(), KlineConfig::default()).unwrap();
        let now = now_us();
        let recent = first_complete_open(now - DAY_US);
        let expired = first_complete_open(now - 31 * DAY_US);
        let handle = db.db().cf_handle(CANDLES_CF).unwrap();
        for ts in [recent, expired] {
            db.db()
                .put_cf(&handle, key("BTCUSDT", ts).unwrap(), candle(ts).encode())
                .unwrap();
        }
        let archive = db
            .db()
            .cf_handle(crate::manager_db::POSITION_UPDATES_CF)
            .unwrap();
        db.db().put_cf(&archive, b"sentinel", b"unchanged").unwrap();
        store.prune().unwrap();
        assert_eq!(
            store.get("BTCUSDT", recent).unwrap().unwrap().vwap(),
            Some(101.0)
        );
        assert!(
            db.db()
                .get_cf(&handle, key("BTCUSDT", expired).unwrap())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            db.db().get_cf(&archive, b"sentinel").unwrap().unwrap(),
            b"unchanged"
        );
        assert!(store.validate_range(now - 31 * DAY_US, now, now).is_err());
        assert!(store.validate_range(now - DAY_US, now + 1, now).is_err());
        assert!(
            KlineConfig {
                retain_days: 31,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn retention_only_compacts_expired_ranges_and_is_a_no_op_when_nothing_expired() {
        let dir = TempDir::new().unwrap();
        let db = ManagerDb::open(dir.path()).unwrap();
        let store = KlineStore::from_db(db.clone(), KlineConfig::default()).unwrap();
        let now = now_us();
        let recent = first_complete_open(now - DAY_US);
        let boundary = first_complete_open(store.cutoff_us(now) + 10 * MINUTE_US);
        let expired: Vec<_> = (0..3)
            .map(|day| first_complete_open(now - (31 + day) * DAY_US))
            .collect();
        let handle = db.db().cf_handle(CANDLES_CF).unwrap();
        let rows = [
            ("BTCUSDT", recent),
            ("BTCUSDT", boundary),
            ("ETHUSDT", recent),
            ("SOLUSDT", recent),
            ("BTC", recent),
        ]
        .into_iter()
        .chain(expired.iter().map(|&ts| ("BTCUSDT", ts)))
        .chain(expired.iter().take(1).map(|&ts| ("SOLUSDT", ts)));
        for (symbol, ts) in rows {
            db.db()
                .put_cf(&handle, key(symbol, ts).unwrap(), candle(ts).encode())
                .unwrap();
        }
        let compactions = || PRUNE_COMPACTIONS.with(|count| count.get());
        let before = compactions();
        let revision = store.revision();
        assert_eq!(store.prune().unwrap(), 4);
        // One compaction per symbol with expired rows; ETHUSDT and BTC are untouched.
        assert_eq!(compactions() - before, 2);
        assert_eq!(store.revision(), revision + 1);
        let retained = [
            ("BTCUSDT", recent),
            ("BTCUSDT", boundary),
            ("ETHUSDT", recent),
            ("SOLUSDT", recent),
            ("BTC", recent),
        ];
        let remaining = || {
            db.db()
                .iterator_cf(&handle, rocksdb::IteratorMode::Start)
                .map(|item| item.unwrap().0.to_vec())
                .collect::<Vec<_>>()
        };
        let mut expected: Vec<_> = retained
            .iter()
            .map(|(symbol, ts)| key(symbol, *ts).unwrap())
            .collect();
        expected.sort();
        assert_eq!(remaining(), expected);

        let after_first = compactions();
        assert_eq!(store.prune().unwrap(), 0);
        assert_eq!(compactions(), after_first);
        assert_eq!(store.revision(), revision + 1);
        assert_eq!(remaining(), expected);
        assert_eq!(
            prefix_successor(&[3, b'B', b'T', 0xff]),
            Some(vec![3, b'B', b'U'])
        );
        assert_eq!(prefix_successor(&[0xff, 0xff]), None);
    }

    #[test]
    #[ignore = "offline storage capacity measurement; 144000 synthetic candles"]
    fn measure_100_symbols_one_day_storage() {
        let dir = TempDir::new().unwrap();
        let db = ManagerDb::open(dir.path()).unwrap();
        let store = KlineStore::from_db(db.clone(), KlineConfig::default()).unwrap();
        let handle = db.db().cf_handle(CANDLES_CF).unwrap();
        let start = now_us().div_euclid(MINUTE_US) * MINUTE_US - DAY_US - MINUTE_US;
        let mut rng = 123456789u64;
        let mut batch = WriteBatch::default();
        let mut raw = 0;
        for symbol_id in 0..100 {
            let symbol = format!("TEST{symbol_id:03}USDT");
            let mut price = (symbol_id as f64 + 1.0) * 13.37;
            for index in 0..1440 {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let random = (rng as f64) / (u64::MAX as f64);
                let close = price * (0.999 + random * 0.002);
                let volume = 10.0 + random * 12345.0;
                let row = Kline {
                    open_ts_us: start + index * MINUTE_US,
                    open: price,
                    close,
                    high: price.max(close) * 1.0001,
                    low: price.min(close) * 0.9999,
                    base_volume: volume,
                    quote_volume: volume * (price + close) * 0.5,
                    trades: (random * 20000.0) as u64,
                };
                let key = key(&symbol, row.open_ts_us).unwrap();
                raw += key.len() + VALUE_BYTES;
                batch.put_cf(&handle, key, row.encode());
                price = close;
            }
        }
        db.db().write(batch).unwrap();
        db.db().flush_cf(&handle).unwrap();
        db.db()
            .compact_range_cf(&handle, None::<&[u8]>, None::<&[u8]>);
        let bytes = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "sst"))
            .map(|path| std::fs::metadata(path).unwrap().len())
            .sum::<u64>();
        assert!(bytes > 0);
        println!(
            "100 symbols x 1440 candles: raw={} bytes, compacted SST={} bytes",
            raw, bytes
        );
        drop(store);
    }
}
#[test]
fn candle_revisions_isolate_windows_and_markets_and_invalidate_after_journal_eviction() {
    let wanted = BTreeMap::from([("BTCUSDT".to_owned(), (100, 200))]);
    let mut changes = CandleChanges::default();
    changes.record(1, Some("BTCUSDT".into()), 200, 300);
    changes.record(2, Some("ETHUSDT".into()), 100, 200);
    assert_eq!(changes.revision_for(&wanted), 0);
    changes.record(3, Some("BTCUSDT".into()), 150, 160);
    assert_eq!(changes.revision_for(&wanted), 3);
    changes.record(4, None, i64::MIN, 100);
    assert_eq!(changes.revision_for(&wanted), 3);
    changes.record(5, None, 199, 201);
    assert_eq!(changes.revision_for(&wanted), 5);
    for revision in 6..=4_110 {
        changes.record(revision, Some("ETHUSDT".into()), 100, 200);
    }
    assert_eq!(changes.pages.len(), 4096);
    assert!(changes.revision_for(&wanted) > 5);
}

//! On-demand theoretical execution from immutable targets and minute candles.
//! No PostgreSQL materialization cursor or realtime BBO dependency.
use crate::config::{AppConfig, TheoreticalFeeRates};
use crate::kline::{KlineStore, MINUTE_US, PricedWindow, first_complete_open, now_us, warm_ranges};
use crate::position_archive::{PositionArchive, PositionUpdateMsg};
use crate::theoretical_execution::{
    ExecutionModel, ExecutionModels, resolve_models, scope_model, scope_window_secs,
};
use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const ZERO_EPSILON: f64 = 1e-12;

#[derive(Clone, Copy)]
pub(crate) enum TimelineWait {
    Initial,
    Browser,
    // A separate theory request or the single 1D worker can keep its queue
    // position without delaying a browser's combined factual response.
    QueuedUntil(tokio::time::Instant),
}

impl TimelineWait {
    pub(crate) fn browser(separate_theory: bool, models: &ExecutionModels) -> Self {
        if separate_theory
            && models
                .values()
                .any(|m| matches!(m, ExecutionModel::StrategyTwap(_)))
        {
            Self::QueuedUntil(tokio::time::Instant::now() + std::time::Duration::from_secs(60))
        } else {
            Self::Browser
        }
    }

    fn deadline(self) -> tokio::time::Instant {
        match self {
            Self::QueuedUntil(deadline) => deadline,
            _ => tokio::time::Instant::now() + std::time::Duration::from_secs(10),
        }
    }
}

mod close_marks;
mod contributions;
mod delta_rows;
use delta_rows::{DeltaRows, Flags, offset};
mod inventory;
mod minute_sweep;
mod strategy;
use inventory::Inventory;
pub use strategy::StrategyNav;
pub(crate) use strategy::{NavPlan, StrategyWindows, WindowError};

#[cfg(test)]
#[path = "theoretical_nav/performance_tests.rs"]
mod performance_tests;

#[cfg(test)]
#[path = "theoretical_nav/retention_tests.rs"]
mod retention_tests;
#[cfg(test)]
#[path = "theoretical_nav/storage_migration_tests.rs"]
mod storage_migration_tests;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct TheoreticalNavPoint {
    pub ts_us: i64,
    pub nav_change_before_fee_quote: f64,
    pub nav_change_after_fee_quote: f64,
    pub estimated_trading_fee_quote: f64,
}
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TheoreticalNavTimeline {
    pub valuation: &'static str,
    pub execution_model: Option<ExecutionModel>,
    pub execution_window_secs: u64,
    pub price_basis: &'static str,
    pub fee_basis: &'static str,
    pub available_from_us: Option<i64>,
    pub latest_point_ts_us: Option<i64>,
    pub points: Vec<TheoreticalNavPoint>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub strategies: Vec<StrategyNav>,
    pub sampled: bool,
    pub loading: bool,
    pub unavailable_reason: Option<String>,
    pub provisional_window_count: usize,
    pub missing_price_count: usize,
    pub legacy_fee_delta_count: usize,
    pub zero_volume_skipped_sample_count: usize,
    pub zero_volume_fallback_sample_count: usize,
}
impl Default for TheoreticalNavTimeline {
    fn default() -> Self {
        Self {
            valuation: "quantity_fifo_window_delta",
            // Factual-first responses have not selected a theoretical model yet.
            execution_model: None,
            execution_window_secs: ExecutionModel::Twap5m.window_secs(),
            price_basis: ExecutionModel::Twap5m.nav_price_basis(),
            fee_basis: "archived_theoretical_rate_or_current_rate_for_legacy_targets",
            available_from_us: None,
            latest_point_ts_us: None,
            points: Vec::new(),
            strategies: Vec::new(),
            sampled: false,
            loading: false,
            unavailable_reason: None,
            provisional_window_count: 0,
            missing_price_count: 0,
            legacy_fee_delta_count: 0,
            zero_volume_skipped_sample_count: 0,
            zero_volume_fallback_sample_count: 0,
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct VirtualDelta {
    pub execution_model: ExecutionModel,
    pub source_id: String,
    pub binding_name: String,
    pub strategy_name: String,
    pub symbol: String,
    pub venue: String,
    pub received_at_us: i64,
    pub seq: u32,
    pub delta_qty: f64,
    pub fee_rate: f64,
    pub archived_taker_fee_rate: Option<f64>,
    pub legacy_fee: bool,
    pub target_signal: i32,
}
pub use crate::kline::MinutePrices as VirtualPrices;

impl VirtualDelta {
    fn inventory_key(&self) -> MarketKey {
        (
            self.source_id.clone(),
            self.symbol.clone(),
            self.venue.clone(),
            matches!(self.execution_model, ExecutionModel::StrategyTwap(_))
                .then(|| self.binding_name.clone()),
        )
    }
    pub fn open_ts_us(&self, index: usize) -> i64 {
        self.execution_model.open_ts_us(self.received_at_us) + index as i64 * MINUTE_US
    }
    pub fn execution_ts_us(&self) -> i64 {
        self.execution_model.execution_ts_us(self.received_at_us)
    }
    pub fn slice_ts_us(&self, index: usize) -> i64 {
        if self.execution_model == ExecutionModel::InstantTaker {
            self.received_at_us
        } else {
            self.open_ts_us(index) + MINUTE_US
        }
    }
    pub fn pricing_end_ts_us(&self) -> i64 {
        self.open_ts_us(0) + self.execution_model.sample_count() as i64 * MINUTE_US
    }
    pub fn prices(&self, store: &KlineStore) -> Result<Option<VirtualPrices>> {
        Ok(self.shared_prices(store)?.map(|p| p.to_minute_prices()))
    }

    fn shared_prices(&self, store: &KlineStore) -> Result<Option<Arc<PricedWindow>>> {
        self.schedule(store, i64::MAX, false)
    }

    // Price only closed minutes. Keep the configured duration on the delta
    // for strategy metadata and for sizing each provisional execution.
    fn schedule(
        &self,
        store: &KlineStore,
        closed: i64,
        allow_prefix: bool,
    ) -> Result<Option<Arc<PricedWindow>>> {
        if !matches!(
            self.venue.as_str(),
            "binance-futures" | "binance-margin" | "okex-futures" | "okex-margin"
        ) {
            return Ok(None);
        }
        store.window_or_prefix(
            &crate::market_data::market_key(&self.venue, &self.symbol)?,
            self.open_ts_us(0),
            self.execution_model,
            closed,
            allow_prefix,
        )
    }

    fn scheduled_quantity(&self, priced: &PricedWindow) -> f64 {
        let total = self.execution_model.sample_count();
        if priced.minutes() == total {
            self.delta_qty
        } else {
            self.delta_qty * (priced.minutes() as f64 / total as f64)
        }
    }
}

#[derive(Default)]
struct MarketDeltaIndex {
    base_target: Option<ArchivedTarget>,
    // Sparse positions of explicit zero targets, indexed before retirement.
    // Preserve the unmodified cumulative series for standard account models.
    clears: VecDeque<usize>,
    retired_clear: Option<f64>,
    base_quantity: f64,
    // Longest archived per-publication duration, bounding schedule overlap.
    longest_paced: u32,
    positions: VecDeque<u32>,
    cumulative_quantity: VecDeque<f64>,
    retired_count: usize,
}

impl MarketDeltaIndex {
    // A clear in the tail also cancels the stable prefix. Subtract the
    // cumulative value at that clear so its roundoff cannot follow a reopen.
    fn clear_baseline(&self, prefix: usize) -> Option<f64> {
        let n = self
            .clears
            .partition_point(|p| *p < self.retired_count + prefix);
        n.checked_sub(1)
            .map(|i| self.cumulative_quantity[self.clears[i] - self.retired_count])
            .or(self.retired_clear)
    }
}

// The optional binding isolates strategy inventory only on opted-in accounts.
type MarketKey = (String, String, String, Option<String>);
type CarriedInventory = BTreeMap<MarketKey, f64>;

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
struct TargetQueryRevision {
    epoch: u64,
    prefixes: Vec<(MarketKey, usize)>,
    tail_revision: Option<u64>,
}

// Shared across deltas. Retention keeps only the last completed target identity
// per isolated market, independent of the interned pricing terms.
#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
struct ArchivedTarget {
    strategy_name: String,
    template_symbol: Option<String>,
    // Duration frozen with the publication; None follows the current template.
    paced_minutes: Option<u32>,
    cleared: bool,
}

// Frozen identity and pricing terms are shared only when all archived fields match.
#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct DeltaTerms {
    market: MarketKey,
    target: ArchivedTarget,
    binding_name: String,
    fee_bits: Option<u64>,
    taker_fee_bits: Option<u64>,
}

struct IndexedDelta {
    terms: Arc<DeltaTerms>,
    received_at_us: i64,
    delta_qty: f64,
}

impl IndexedDelta {
    fn for_query(
        &self,
        flags: Flags,
        model: ExecutionModel,
        rates: &BTreeMap<String, TheoreticalFeeRates>,
    ) -> Result<VirtualDelta> {
        let terms = &self.terms;
        let (source, symbol, venue, _) = &terms.market;
        let archived_taker_fee_rate = terms.taker_fee_bits.map(f64::from_bits);
        let archived_fee = if model == ExecutionModel::InstantTaker {
            archived_taker_fee_rate
        } else {
            terms.fee_bits.map(f64::from_bits)
        };
        let fee_rate = match archived_fee {
            Some(fee) => fee,
            None if model == ExecutionModel::InstantTaker => rates
                .get(source)
                .map_or(f64::NAN, |fees| fees.taker_for_symbol(symbol)),
            None => rates
                .get(source)
                .with_context(|| format!("missing theoretical fee for {source}"))?
                .for_symbol(symbol),
        };
        ensure!(fee_rate.is_finite(), "invalid theoretical fee");
        Ok(VirtualDelta {
            execution_model: model,
            source_id: source.clone(),
            symbol: symbol.clone(),
            venue: venue.clone(),
            binding_name: terms.binding_name.clone(),
            strategy_name: terms.target.strategy_name.clone(),
            archived_taker_fee_rate,
            received_at_us: self.received_at_us,
            seq: flags.seq,
            delta_qty: self.delta_qty,
            fee_rate,
            legacy_fee: archived_fee.is_none(),
            target_signal: flags.target_signal,
        })
    }
}

type OpeningWindows = BTreeMap<(String, String), BTreeSet<usize>>;

struct TargetQueryInputs {
    opening_windows: OpeningWindows,
    deltas: Vec<VirtualDelta>,
    carry: CarriedInventory,
    revision: TargetQueryRevision,
    replay: Option<crate::nav::daily::ReplayGuard>,
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
struct CurveQueryKey {
    execution_models: NavPlan,
    closed_through: Option<i64>,
    start: i64,
    end: i64,
    max_points: usize,
    sources: Vec<String>,
    fees: Vec<(String, u64, Vec<(String, u64)>, u64, Vec<(String, u64)>)>,
    target_revision: TargetQueryRevision,
    candle_revision: u64,
}

#[derive(Default)]
struct TargetCacheState {
    epoch: u64,
    cursor: Option<(i64, u32)>,
    latest: BTreeMap<(String, String), LatestTargets>,
    delta_terms: BTreeSet<Arc<DeltaTerms>>,
    deltas: DeltaRows,
    tail_deltas: DeltaRows,
    tail_messages: u64,
    delta_base: usize,
    markets: BTreeMap<MarketKey, MarketDeltaIndex>,
    tail_markets: BTreeMap<MarketKey, MarketDeltaIndex>,
    revision: u64,
}

impl TargetCacheState {
    fn delta_storage(&self) -> (usize, usize) {
        let count = self.deltas.len() + self.tail_deltas.len();
        (
            count,
            self.deltas.buffer_bytes() + self.tail_deltas.buffer_bytes(),
        )
    }

    /// Retention is a physical prefix removal, not new target content. Keep the
    /// exact cumulative values and retire each old delta once, without replay.
    fn retire_before(&mut self, floor: (i64, u32)) -> Result<()> {
        while self.deltas.front_key().is_some_and(|key| key < floor) {
            let delta = self.deltas.pop_front().unwrap();
            let index = self
                .markets
                .get_mut(&delta.terms.market)
                .context("missing retained market index")?;
            ensure!(
                index.positions.pop_front() == Some(self.delta_base as u32),
                "retained market offset mismatch"
            );
            index.base_quantity = index
                .cumulative_quantity
                .pop_front()
                .context("missing retained prefix quantity")?;
            if delta.terms.target.cleared {
                ensure!(
                    index.clears.pop_front() == Some(index.retired_count),
                    "retained clear offset mismatch"
                );
                index.retired_clear = Some(index.base_quantity);
            }
            if delta.terms.market.3.is_some()
                && index.base_target.as_ref() != Some(&delta.terms.target)
            {
                index.base_target = Some(delta.terms.target.clone());
            }
            index.retired_count = index
                .retired_count
                .checked_add(1)
                .context("retired market count overflow")?;
            // Queries own their projected data. When only this retiring row and
            // the stable pool own the terms, no retained row needs them again.
            if Arc::strong_count(&delta.terms) == 2 {
                self.delta_terms.remove(delta.terms.as_ref());
            }
            self.delta_base = self
                .delta_base
                .checked_add(1)
                .context("retained delta offset overflow")?;
        }
        Ok(())
    }
    fn query_revision(&self, source_ids: &[String], end: i64) -> TargetQueryRevision {
        let selected = |market: &MarketKey| source_ids.is_empty() || source_ids.contains(&market.0);
        let mut prefixes = self
            .markets
            .iter()
            .filter(|(market, _)| selected(market))
            .filter_map(|(market, index)| {
                let count = index.positions.partition_point(|p| {
                    self.deltas[offset(*p, self.delta_base)].received_at_us <= end
                }) + index.retired_count;
                (count != 0 || clean_zero(index.base_quantity) != 0.0)
                    .then(|| (market.clone(), count))
            })
            .collect::<BTreeMap<_, _>>();
        let mut has_tail = false;
        for (market, index) in &self.tail_markets {
            if selected(market)
                && index
                    .positions
                    .front()
                    .is_some_and(|p| self.tail_deltas[*p as usize].received_at_us <= end)
            {
                has_tail = true;
                prefixes.entry(market.clone()).or_insert(0);
            }
        }
        TargetQueryRevision {
            epoch: self.epoch,
            prefixes: prefixes.into_iter().collect(),
            tail_revision: has_tail.then_some(self.revision),
        }
    }
}

#[derive(Serialize)]
pub struct TargetHistoryStatus {
    pub ready: bool,
    pub loading: bool,
    pub processed_messages: u64,
    pub retained_deltas: Option<usize>,
    /// Reserved row buffers only. Excludes shared terms and per-market indexes.
    pub delta_buffer_bytes: Option<usize>,
    pub last_error: Option<String>,
}

/// Rebuild once in the background, then fold only newly archived publications.
/// This is a disposable metadata cache; RocksDB remains the durable source.
pub struct TheoreticalTargetCache {
    archive: Arc<PositionArchive>,
    config: Arc<AppConfig>,
    state: Mutex<TargetCacheState>,
    ready: AtomicBool,
    loading: AtomicBool,
    processed_messages: AtomicU64,
    error: Mutex<Option<String>>,
    changed: tokio::sync::Notify,
    contributions: contributions::Cache,
    curves: crate::analysis::QueryCache<CurveQueryKey, TheoreticalNavTimeline>,
}
impl TheoreticalTargetCache {
    pub fn new(config: Arc<AppConfig>, archive: Arc<PositionArchive>) -> Arc<Self> {
        Arc::new(Self {
            contributions: contributions::Cache::new(
                config.dashboard.agg_trade_sources.clone(),
                archive.manager_db().clone(),
            ),
            archive,
            config,
            state: Mutex::new(TargetCacheState::default()),
            ready: AtomicBool::new(false),
            loading: AtomicBool::new(false),
            processed_messages: AtomicU64::new(0),
            error: Mutex::new(None),
            changed: tokio::sync::Notify::new(),
            curves: crate::analysis::QueryCache::new(16),
        })
    }
    pub fn status(&self) -> TargetHistoryStatus {
        let ready = self.ready.load(Ordering::Acquire);
        // Status stays responsive during a full archive scan.
        let storage = if ready {
            self.state.try_lock().ok().map(|s| s.delta_storage())
        } else {
            None
        };
        TargetHistoryStatus {
            ready,
            retained_deltas: storage.map(|(count, _)| count),
            delta_buffer_bytes: storage.map(|(_, bytes)| bytes),
            loading: self.loading.load(Ordering::Acquire),
            processed_messages: self.processed_messages.load(Ordering::Relaxed),
            last_error: self.error.lock().unwrap().clone(),
        }
    }
    pub fn refresh(self: &Arc<Self>) {
        if self.loading.load(Ordering::Acquire) {
            return;
        }
        if self.ready.load(Ordering::Acquire) {
            let state = self.state.lock().unwrap();
            let (revision, _, _) = self
                .archive
                .target_changes_since(state.revision, state.cursor);
            if revision == state.revision {
                return;
            }
        }
        if self
            .loading
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let cache = self.clone();
        tokio::task::spawn_blocking(move || {
            let result = cache.refresh_blocking();
            *cache.error.lock().unwrap() = result.err().map(|error| error.to_string());
            cache.loading.store(false, Ordering::Release);
            cache.changed.notify_waiters();
        });
    }
    fn refresh_blocking(&self) -> Result<()> {
        if self.ready.load(Ordering::Acquire)
            && !self.config.dashboard.strategy_twap_sources.is_empty()
            && self.error.lock().unwrap().is_none()
        {
            let _permit = futures_executor::block_on(crate::nav::daily::day_theory_lock_async());
            if self.refresh_index(true)? {
                return Ok(());
            }
        }
        // Release the short-query permit and all index locks before waiting.
        let _permit = crate::nav::daily::replay_lock();
        self.refresh_index(false).map(|_| ())
    }

    fn refresh_index(&self, small_only: bool) -> Result<bool> {
        let started = std::time::Instant::now();
        let initial = !self.ready.load(Ordering::Acquire);
        let processed_before = self.processed_messages.load(Ordering::Relaxed);
        let mut state = self.state.lock().unwrap();
        let retention_guard = self.archive.retention_read();
        let (revision, late_invalidated, retained) = self
            .archive
            .target_changes_since(state.revision, state.cursor);
        let floor = self.archive.retention_floor();
        let invalidated =
            late_invalidated || (retained && state.cursor.is_none_or(|cursor| cursor < floor));
        // Check after taking the state and retention locks, before changing
        // any prefix. Count the two-minute tail that must be read again.
        if small_only
            && (initial
                || state.cursor.is_none()
                || invalidated
                || retained
                || state
                    .tail_messages
                    .saturating_add(revision.saturating_sub(state.revision))
                    > 2048)
        {
            return Ok(false);
        }
        if invalidated {
            let epoch = state
                .epoch
                .checked_add(1)
                .context("target cache epoch exhausted")?;
            *state = TargetCacheState::default();
            state.epoch = epoch;
            self.ready.store(false, Ordering::Release);
        } else if retained {
            state.retire_before(floor)?;
        }
        if state.cursor.is_none() {
            let (floor, checkpoint) = self.archive.boundary();
            for ((source_id, binding), mut latest) in checkpoint.latest {
                if let Some(source) = self
                    .config
                    .sources
                    .iter()
                    .find(|s| s.enabled && s.id == source_id)
                {
                    latest.venue = source.venue.clone();
                    if self
                        .config
                        .dashboard
                        .strategy_twap_sources
                        .contains(&source_id)
                    {
                        // The account checkpoint nets opposing strategies. Restore
                        // the per-binding opening quantities from its frozen targets.
                        for (symbol, qty) in &latest.targets {
                            let venue =
                                crate::exec_routing::archived_symbol_market(&source.venue, symbol)?;
                            let index = state
                                .markets
                                .entry((
                                    source_id.clone(),
                                    symbol.clone(),
                                    venue.into(),
                                    Some(binding.clone()),
                                ))
                                .or_default();
                            index.base_quantity = *qty;
                            index.base_target = Some(ArchivedTarget {
                                strategy_name: latest.position_strategy_name.clone(),
                                template_symbol: None,
                                paced_minutes: None,
                                cleared: false,
                            });
                        }
                    }
                    state.latest.insert((source_id, binding), latest);
                }
            }
            for ((source_id, symbol), quantity) in checkpoint.cumulative {
                if self
                    .config
                    .dashboard
                    .strategy_twap_sources
                    .contains(&source_id)
                {
                    continue;
                }
                if let Some(source) = self
                    .config
                    .sources
                    .iter()
                    .find(|s| s.enabled && s.id == source_id)
                {
                    let venue =
                        crate::exec_routing::archived_symbol_market(&source.venue, &symbol)?
                            .to_string();
                    state
                        .markets
                        .entry((source_id, symbol, venue, None))
                        .or_default()
                        .base_quantity = quantity;
                }
            }
            // The scan excludes its cursor; use the predecessor of the exclusive floor.
            state.cursor = crate::position_archive::retention::predecessor(floor);
        }
        // Re-read the recent tail. HTTP publications commonly complete out of
        // timestamp order; older late inserts explicitly invalidate the base.
        let stable_end = now_us() - 120 * 1_000_000;
        let after = state.cursor;
        self.archive.visit_target_updates_guarded(
            &retention_guard,
            after,
            stable_end,
            |message| {
                ingest_target(&self.config, &mut state, &message)?;
                state.cursor = Some((message.received_at_us, message.seq));
                self.processed_messages.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        )?;
        let mut tail = TargetCacheState {
            latest: state.latest.clone(),
            ..Default::default()
        };
        self.archive.visit_target_updates_guarded(
            &retention_guard,
            state.cursor,
            now_us(),
            |message| {
                ingest_target(&self.config, &mut tail, &message)?;
                tail.tail_messages += 1;
                self.processed_messages.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        )?;
        state.tail_messages = tail.tail_messages;
        state.tail_deltas = tail.deltas;
        state.tail_markets = tail.markets;
        state.revision = revision;
        self.ready.store(true, Ordering::Release);
        if initial || invalidated {
            let (retained_deltas, delta_buffer_bytes) = state.delta_storage();
            tracing::info!(
                initial,
                invalidated,
                retained_deltas,
                delta_buffer_bytes,
                stable_terms = state.delta_terms.len(),
                processed_messages =
                    self.processed_messages.load(Ordering::Relaxed) - processed_before,
                duration_ms = started.elapsed().as_millis(),
                "rebuilt theoretical target index"
            );
        }
        Ok(true)
    }
    #[cfg(test)]
    async fn query(
        self: &Arc<Self>,
        fee_rates: BTreeMap<String, TheoreticalFeeRates>,
        end: i64,
        source_ids: &[String],
        strategy: Option<&str>,
    ) -> Result<Option<Vec<VirtualDelta>>> {
        let models = resolve_models(&self.config, source_ids)?;
        Ok(self
            .query_inputs(fee_rates, end, source_ids, strategy, None, None, models)
            .await?
            .map(|inputs| inputs.deltas))
    }

    async fn ready_for_query(self: &Arc<Self>, policy: TimelineWait) -> Result<bool> {
        self.refresh();
        if !matches!(policy, TimelineWait::Initial) && !self.ready.load(Ordering::Acquire) {
            // A browser timeline can publish its factual curve during the initial rebuild.
            if let Some(error) = self.error.lock().unwrap().clone() {
                bail!("target history cache: {error}");
            }
            return Ok(false);
        }
        let wait = async {
            loop {
                let changed = self.changed.notified();
                // Ready data must include the completed incremental refresh too.
                if !self.loading.load(Ordering::Acquire) {
                    if let Some(error) = self.error.lock().unwrap().clone() {
                        bail!("target history cache: {error}");
                    }
                    if self.ready.load(Ordering::Acquire) {
                        return Ok(());
                    }
                }
                changed.await;
            }
        };
        match tokio::time::timeout_at(policy.deadline(), wait).await {
            Ok(result) => result?,
            Err(_) => return Ok(false),
        }
        Ok(true)
    }

    /// Binary-search each source/market's prefix quantity rather than replaying
    /// every old delta to establish the requested window's initial inventory.
    async fn query_inputs(
        self: &Arc<Self>,
        fee_rates: BTreeMap<String, TheoreticalFeeRates>,
        end: i64,
        source_ids: &[String],
        strategy: Option<&str>,
        nav_start: Option<i64>,
        received_start: Option<i64>,
        plan: impl Into<NavPlan>,
    ) -> Result<Option<TargetQueryInputs>> {
        if !self.ready_for_query(TimelineWait::Initial).await? {
            return Ok(None);
        }
        self.ready_inputs(
            fee_rates,
            end,
            source_ids,
            strategy,
            nav_start,
            received_start,
            plan.into(),
            TimelineWait::Initial,
        )
        .await
    }

    // Timeline requests already checked readiness before the curve cache.
    // Do not start a second tail scan if new targets arrived during that check.
    async fn ready_inputs(
        self: &Arc<Self>,
        fee_rates: BTreeMap<String, TheoreticalFeeRates>,
        end: i64,
        source_ids: &[String],
        strategy: Option<&str>,
        nav_start: Option<i64>,
        received_start: Option<i64>,
        plan: NavPlan,
        policy: TimelineWait,
    ) -> Result<Option<TargetQueryInputs>> {
        let small = matches!(policy, TimelineWait::QueuedUntil(_))
            && source_ids.len() == 1
            && nav_start.is_some_and(|start| {
                (0..=crate::kline::DAY_US).contains(&end.saturating_sub(start))
            })
            && matches!(
                plan.models.get(&source_ids[0]),
                Some(ExecutionModel::StrategyTwap(1..=60))
            );
        let cache = self.clone();
        let source_ids = source_ids.to_vec();
        let strategy = strategy.map(str::to_owned);
        let project = Arc::new(move |replay: Option<crate::nav::daily::ReplayGuard>| -> Result<Option<TargetQueryInputs>> {
            let limited = replay.as_ref().is_some_and(|guard| guard.day_theory);
            let state = cache.state.lock().unwrap();
            if let Some(error) = cache.error.lock().unwrap().clone() {
                bail!("target history cache: {error}");
            }
            if !cache.ready.load(Ordering::Acquire) {
                return Ok(None);
            }
            let _retained = cache.archive.retention_read();
            let floor = cache.archive.retention_floor();
            ensure!(
                floor == (1, 0)
                    || nav_start
                        .or(received_start)
                        .is_none_or(|start| start >= floor.0),
                "requested theoretical signals are in the offline archive"
            );
            let mut carry = CarriedInventory::new();
            let mut opening = BTreeMap::new();
            let mut overlapping = BTreeSet::new();
            let mut selected = Vec::new();
            let mut bindings = BTreeSet::new();
            for (tail, markets, values, base) in [
                (false, &state.markets, &state.deltas, state.delta_base),
                (true, &state.tail_markets, &state.tail_deltas, 0),
            ] {
                for (market, index) in markets {
                    if !source_ids.is_empty() && !source_ids.contains(&market.0) {
                        continue;
                    }
                    let end_index = index
                        .positions
                        .partition_point(|position| values[offset(*position,base)].received_at_us <= end);
                    let first_index = nav_start.map_or_else(
                        || {
                            received_start.map_or(0, |start| {
                                index
                                    .positions
                                    .partition_point(|position| {
                                        values[offset(*position,base)].received_at_us < start
                                    })
                                    .min(end_index)
                            })
                        },
                        |start| {
                            index
                                .positions
                                .partition_point(|position| {
                                    // Completion is not monotone when adjacent
                                    // signals use different durations. Partition
                                    // on a conservative bound, then check each.
                                    plan.overlap_bound(&market.0, index.longest_paced)
                                        .execution_ts_us(values[offset(*position,base)].received_at_us)
                                        < start
                                })
                                .min(end_index)
                        },
                    );
                    // Check the real projected size before cloning any deltas.
                    // A larger projection retries from scratch on the normal budget.
                    if limited {
                        bindings.insert(market.3.as_deref());
                        if selected.len() + (end_index - first_index) > 65_536
                            || (carry.len() >= 512 && !carry.contains_key(market))
                            || bindings.len() > 64 {
                            return Ok(None);
                        }
                    }
                    if nav_start.is_some() {
                        let prefix = if first_index > 0 {
                            index.cumulative_quantity[first_index - 1]
                        } else {
                            index.base_quantity
                        };
                        if !matches!(plan.models[&market.0], ExecutionModel::StrategyTwap(_)) {
                            let mut key = market.clone();
                            key.3 = None;
                            *carry.entry(key).or_default() += prefix;
                        } else {
                            // An empty tail prefix must not replace stable history.
                            let target = if first_index > 0 {
                                Some(&values[offset(index.positions[first_index - 1], base)].terms.target)
                            } else {
                                index.base_target.as_ref()
                            };
                            if let Some(target) = target {
                                opening.insert(market, target);
                            }
                            if let Some(zero) = index.clear_baseline(first_index) {
                                carry.insert(market.clone(), prefix - zero);
                            } else {
                                *carry.entry(market.clone()).or_default() += prefix;
                            }
                        }
                    }
                    selected.extend(
                        index
                            .positions
                            .iter()
                            .skip(first_index)
                            .take(end_index - first_index)
                            .map(|position| (tail, offset(*position,base))),
                    );
                }
            }
            selected.sort_unstable();
            let mut deltas = Vec::new();
            for (tail, position) in selected {
                let (delta, flags) = if tail {
                    state.tail_deltas.row(position)
                } else {
                    state.deltas.row(position)
                };
                if strategy
                    .as_deref()
                    .is_some_and(|name| name != delta.terms.target.strategy_name)
                {
                    continue;
                }
                let model = plan.model(&delta.terms)?;
                if nav_start
                    .is_some_and(|start| model.execution_ts_us(delta.received_at_us) < start)
                {
                    let market = &delta.terms.market;
                    if matches!(model, ExecutionModel::StrategyTwap(_)) {
                        opening.insert(market, &delta.terms.target);
                        // A later short clear can finish before a prior long TWAP.
                        // Preserve their signed deltas until that TWAP completes.
                        if delta.terms.target.cleared && !overlapping.contains(market) {
                            carry.remove(market);
                            continue;
                        }
                    }
                    *carry.entry(market.clone()).or_default() += delta.delta_qty;
                } else {
                    if matches!(model, ExecutionModel::StrategyTwap(_))
                        && nav_start.is_some_and(|start| delta.received_at_us < start)
                    {
                        overlapping.insert(&delta.terms.market);
                    }
                    deltas.push(delta.for_query(flags, model, &fee_rates)?);
                }
            }
            let mut opening_windows = OpeningWindows::new();
            for (market, target) in opening {
                if let Some(binding) = &market.3
                    && carry.get(market).is_some_and(|q| clean_zero(*q) != 0.0)
                    && let Some(minutes) = plan.minutes(market, binding, target)
                {
                    opening_windows.entry((market.0.clone(), binding.clone()))
                        .or_default().insert(minutes as usize);
                }
            }
            carry.retain(|_, quantity| clean_zero(*quantity) != 0.0);
            let revision = state.query_revision(&source_ids, end);
            Ok(Some(TargetQueryInputs {
                opening_windows,
                deltas,
                carry,
                revision,
                replay,
            }))
        });
        // Transfer each permit to the blocking worker so cancellation cannot
        // let another query start while it still owns the projection.
        if small {
            let Ok(permit) = tokio::time::timeout_at(
                policy.deadline(),
                crate::nav::daily::day_theory_lock_async(),
            )
            .await
            else {
                return Ok(None);
            };
            let bounded = project.clone();
            if let Some(inputs) = tokio::task::spawn_blocking(move || bounded(Some(permit)))
                .await
                .context("day theory target reader failed")??
            {
                return Ok(Some(inputs));
            }
        }
        let replay = if nav_start.is_some() {
            let Ok(permit) =
                tokio::time::timeout_at(policy.deadline(), crate::nav::daily::replay_lock_async())
                    .await
            else {
                return Ok(None);
            };
            Some(permit)
        } else {
            None
        };
        tokio::task::spawn_blocking(move || project(replay))
            .await
            .context("theoretical target reader failed")?
    }
}

fn ingest_target(
    config: &AppConfig,
    state: &mut TargetCacheState,
    message: &PositionUpdateMsg,
) -> Result<()> {
    for account in &message.published_accounts {
        let Some(source) = config
            .sources
            .iter()
            .find(|s| s.enabled && s.id == account.source_id)
        else {
            continue;
        };
        let key = (account.source_id.clone(), account.binding_name.clone());
        let next = LatestTargets {
            position_strategy_name: message.strategy.strategy_name.clone(),
            venue: source.venue.clone(),
            targets: crate::position_archive::normalized_account_targets(message, account)?,
            received_at_us: message.received_at_us,
            update_seq: message.seq,
        };
        if target_positions_changed(state.latest.get(&key), &next) {
            for (symbol, quantity) in changed_targets(state.latest.get(&key), &next) {
                let archived_fee = account.fee_for_symbol(&symbol);
                let fee_rate = archived_fee.unwrap_or(0.0);
                ensure!(fee_rate.is_finite(), "invalid archived theoretical fee");
                let target_signal = account
                    .target_projection
                    .as_ref()
                    .map_or(&message.strategy.targets, |p| &p.targets)
                    .get(&symbol)
                    .map(|target| target.signal)
                    .unwrap_or(0);
                let venue =
                    crate::exec_routing::archived_symbol_market(&next.venue, &symbol)?.to_string();
                let taker_fee_bits = account.taker_fee_for_symbol(&symbol).map(f64::to_bits);
                let separate = config.dashboard.strategy_twap_sources.contains(&source.id);
                let template_symbol = if separate {
                    account.target_projection.as_ref().and_then(|projection| {
                        projection
                            .matched
                            .iter()
                            .find(|(_, mapped)| mapped.symbol == symbol)
                            .map(|(input, _)| input.clone())
                    })
                } else {
                    None
                };
                // Cash markets kept their template, so only futures were paced.
                let paced_minutes = message
                    .strategy
                    .paced_twap_minutes
                    .filter(|_| separate && !venue.ends_with("-margin"))
                    .map(u32::try_from)
                    .transpose()?;
                let terms = DeltaTerms {
                    target: ArchivedTarget {
                        strategy_name: next.position_strategy_name.clone(),
                        template_symbol,
                        paced_minutes,
                        cleared: separate && !next.targets.contains_key(&symbol),
                    },
                    market: (
                        source.id.clone(),
                        symbol,
                        venue,
                        separate.then(|| account.binding_name.clone()),
                    ),
                    binding_name: account.binding_name.clone(),
                    fee_bits: archived_fee.map(f64::to_bits),
                    taker_fee_bits,
                };
                let terms = match state.delta_terms.get(&terms) {
                    Some(existing) => Arc::clone(existing),
                    None => {
                        let shared = Arc::new(terms);
                        state.delta_terms.insert(shared.clone());
                        shared
                    }
                };
                ensure!(
                    state.deltas.len() < u32::MAX as usize,
                    "too many live target deltas"
                );
                let position = state
                    .delta_base
                    .checked_add(state.deltas.len())
                    .context("target index offset overflow")?;
                let index = match state.markets.get_mut(&terms.market) {
                    Some(index) => index,
                    None => state.markets.entry(terms.market.clone()).or_default(),
                };
                index.longest_paced = index.longest_paced.max(paced_minutes.unwrap_or(0));
                if terms.target.cleared {
                    index
                        .clears
                        .push_back(index.retired_count + index.positions.len());
                }
                state.deltas.push_back(
                    IndexedDelta {
                        terms,
                        received_at_us: next.received_at_us,
                        delta_qty: quantity,
                    },
                    Flags {
                        seq: next.update_seq,
                        target_signal,
                    },
                );
                index.positions.push_back(position as u32);
                index.cumulative_quantity.push_back(
                    index
                        .cumulative_quantity
                        .back()
                        .copied()
                        .unwrap_or(index.base_quantity)
                        + quantity,
                );
            }
        }
        state.latest.insert(key, next);
    }
    Ok(())
}

fn add_range(ranges: &mut BTreeMap<String, (i64, i64)>, symbol: &str, start: i64, end: i64) {
    ranges
        .entry(symbol.into())
        .and_modify(|range| {
            range.0 = range.0.min(start);
            range.1 = range.1.max(end);
        })
        .or_insert((start, end));
}
pub async fn prepare_acquisition(
    fees: BTreeMap<String, TheoreticalFeeRates>,
    targets: &Arc<TheoreticalTargetCache>,
    store: &KlineStore,
    start: i64,
    end: i64,
    source_ids: &[String],
    strategy: Option<&str>,
    reference_model: crate::theoretical_execution::ExecutionModel,
) -> Result<(Vec<VirtualDelta>, Vec<String>, ExecutionModels)> {
    store.validate_range(start, end, now_us())?;
    ensure!(store.enabled(), "分钟 K 线理论分析未启用");
    // Older target metadata establishes deltas only; no older market data is read.
    let mut models = resolve_models(&targets.config, source_ids)?;
    crate::theoretical_execution::select_reference(&mut models, reference_model);
    let received_start = (start - 300 * 1_000_000).max(store.cutoff_us(now_us()));
    let Some(TargetQueryInputs { deltas, .. }) = targets
        .query_inputs(
            fees,
            end,
            source_ids,
            strategy,
            None,
            Some(received_start),
            models.clone(),
        )
        .await?
    else {
        return Ok((
            Vec::new(),
            vec!["目标历史正在后台读取，请稍后重新查询".into()],
            models,
        ));
    };
    // The five-minute signal lookup bound is applied before cloning metadata;
    // short cost queries must not copy the source's entire target history.
    let mut ranges = BTreeMap::new();
    for delta in &deltas {
        if matches!(
            delta.venue.as_str(),
            "binance-futures" | "binance-margin" | "okex-futures" | "okex-margin"
        ) {
            add_range(
                &mut ranges,
                &crate::market_data::market_key(&delta.venue, &delta.symbol)?,
                if delta.execution_model == ExecutionModel::Twap5m {
                    delta.open_ts_us(0)
                } else {
                    ExecutionModel::InstantTaker.open_ts_us(delta.received_at_us)
                },
                if delta.execution_model == ExecutionModel::Twap5m {
                    delta.pricing_end_ts_us()
                } else {
                    ExecutionModel::Vwap3m.open_ts_us(delta.received_at_us) + 3 * MINUTE_US
                },
            );
        }
    }
    let warm = warm_ranges(store, ranges).await;
    Ok((deltas, warm.errors, models))
}

pub async fn load_timeline(
    fees: BTreeMap<String, TheoreticalFeeRates>,
    targets: &Arc<TheoreticalTargetCache>,
    store: &KlineStore,
    start: i64,
    end: i64,
    source_ids: &[String],
    max_points: usize,
    reference_model: crate::theoretical_execution::ExecutionModel,
) -> Result<TheoreticalNavTimeline> {
    let mut models = resolve_models(&targets.config, source_ids)?;
    crate::theoretical_execution::select_reference(&mut models, reference_model);
    load_timeline_with_models(
        fees,
        targets,
        store,
        start,
        end,
        source_ids,
        max_points,
        models,
        now_us(),
        TimelineWait::Initial,
    )
    .await
}

pub(crate) fn effective_timeline_end(
    models: &crate::theoretical_execution::ExecutionModels,
    end: i64,
    as_of: i64,
) -> i64 {
    let sample_count = models
        .values()
        .map(|model| match model {
            ExecutionModel::StrategyTwap(_) => 1,
            _ => model.sample_count(),
        })
        .max()
        .unwrap_or(5) as i64;
    end.min(as_of.div_euclid(MINUTE_US) * MINUTE_US - (sample_count - 1) * MINUTE_US)
}

pub(crate) async fn load_timeline_with_models(
    fees: BTreeMap<String, TheoreticalFeeRates>,
    targets: &Arc<TheoreticalTargetCache>,
    store: &KlineStore,
    start: i64,
    end: i64,
    source_ids: &[String],
    max_points: usize,
    plan: impl Into<NavPlan>,
    as_of: i64,
    policy: TimelineWait,
) -> Result<TheoreticalNavTimeline> {
    let plan = plan.into();
    let models = &plan.models;
    let strategy_twap = models
        .values()
        .any(|m| matches!(m, ExecutionModel::StrategyTwap(_)));
    let model = if strategy_twap
        && models
            .values()
            .all(|m| matches!(m, ExecutionModel::StrategyTwap(_)))
    {
        models.values().max().copied()
    } else {
        scope_model(models)
    };
    let mut output = TheoreticalNavTimeline {
        execution_model: model,
        execution_window_secs: scope_window_secs(models),
        price_basis: model.map_or(
            "source_specific_execution+closed_1m_close_mark",
            ExecutionModel::nav_price_basis,
        ),
        fee_basis: if model == Some(ExecutionModel::InstantTaker) {
            "archived_taker_rate_or_current_taker_rate_for_legacy_targets"
        } else {
            "archived_theoretical_rate_or_current_rate_for_legacy_targets"
        },
        available_from_us: Some(first_complete_open(store.cutoff_us(now_us())) + MINUTE_US),
        ..Default::default()
    };
    if strategy_twap
        && output.execution_window_secs >= (as_of - store.cutoff_us(as_of)) as u64 / 1_000_000
    {
        output.unavailable_reason = Some("策略 TWAP 窗口超出分钟行情保留范围，无法回算".into());
        return Ok(output);
    }
    let retained_from = targets.archive.retention_floor().0;
    if retained_from > 1 && start < retained_from {
        output.available_from_us = Some(
            output
                .available_from_us
                .unwrap_or(retained_from)
                .max(retained_from),
        );
        output.unavailable_reason = Some("所选区间的仓位信号已归档，请查询保留区间".into());
        return Ok(output);
    }
    if !store.enabled() {
        output.unavailable_reason = Some("分钟 K 线理论分析未启用".into());
        return Ok(output);
    }
    if let Err(error) = store.validate_range(start, end, now_us()) {
        output.unavailable_reason = Some(error.to_string());
        return Ok(output);
    }
    let baseline_open = start.div_euclid(MINUTE_US) * MINUTE_US - MINUTE_US;
    if baseline_open < store.cutoff_us(now_us()) {
        output.unavailable_reason =
            Some("区间起点没有保留范围内的完整分钟基准价，请将起点后移一分钟".into());
        return Ok(output);
    }
    let mut sources = source_ids.to_vec();
    sources.sort();
    sources.dedup();
    let curve_fees: Vec<_> = fees
        .iter()
        .filter(|(source, _)| sources.is_empty() || sources.contains(source))
        .map(|(source, rate)| {
            (
                source.clone(),
                rate.default.to_bits(),
                rate.by_quote
                    .iter()
                    .map(|(quote, fee)| (quote.clone(), fee.to_bits()))
                    .collect(),
                rate.taker_default.to_bits(),
                rate.taker_by_quote
                    .iter()
                    .map(|(quote, fee)| (quote.clone(), fee.to_bits()))
                    .collect(),
            )
        })
        .collect();
    let effective_end = effective_timeline_end(models, end, as_of);
    if effective_end < start {
        output.loading = true;
        output.unavailable_reason = Some(if strategy_twap {
            "所选区间第一分钟尚未收盘".into()
        } else if model == Some(ExecutionModel::InstantTaker) {
            "信号所在分钟尚未收盘，等待分钟行情缓存完成".into()
        } else {
            format!(
                "{}分钟理论执行窗口尚未完整收盘，请稍后查询",
                output.execution_window_secs / 60
            )
        });
        return Ok(output);
    }
    let pricing_span =
        models.values().map(|m| m.sample_count()).max().unwrap_or(5) as i64 * MINUTE_US;
    // A schedule crossing the baseline needs its earlier volume/price samples
    // too: changing one can alter the quantity carried into this window.
    let range_start = baseline_open.saturating_sub(pricing_span);
    let range_end = effective_end.saturating_add(pricing_span);
    let price_ranges_for =
        |revision: &TargetQueryRevision| -> Result<BTreeMap<String, (i64, i64)>> {
            revision
                .prefixes
                .iter()
                .filter(|((_, _, venue, _), _)| {
                    matches!(
                        venue.as_str(),
                        "binance-futures" | "binance-margin" | "okex-futures" | "okex-margin"
                    )
                })
                .map(|((_, symbol, venue, _), _)| {
                    Ok((
                        crate::market_data::market_key(venue, symbol)?,
                        (range_start, range_end),
                    ))
                })
                .collect()
        };
    let history_loading = || TheoreticalNavTimeline {
        loading: true,
        unavailable_reason: Some(if targets.ready.load(Ordering::Acquire) {
            "正在等待目标历史增量更新，完成后自动更新曲线".into()
        } else {
            "目标历史正在后台读取，完成后自动更新曲线".into()
        }),
        ..output.clone()
    };
    let cache_curve = end.saturating_sub(start) <= crate::nav::daily::RECENT_QUERY_US;
    let closed_through =
        strategy_twap.then(|| range_end.min(as_of.div_euclid(MINUTE_US) * MINUTE_US));
    // A completed, fixed window need not queue behind an unrelated tail
    // refresh. Require a complete proof covering every intervening write.
    let cached_curve = || -> Result<Option<TheoreticalNavTimeline>> {
        if !cache_curve || !targets.ready.load(Ordering::Acquire) {
            return Ok(None);
        }
        let Ok(state) = targets.state.try_lock() else {
            return Ok(None);
        };
        if !targets.ready.load(Ordering::Acquire)
            || targets.error.lock().unwrap().is_some()
            || !targets
                .archive
                .targets_unchanged_through(state.revision, effective_end)
        {
            return Ok(None);
        }
        let target_revision = state.query_revision(&sources, effective_end);
        let key = CurveQueryKey {
            execution_models: plan.clone(),
            closed_through,
            start,
            end: effective_end,
            max_points,
            sources: sources.clone(),
            fees: curve_fees.clone(),
            candle_revision: store.range_revision(&price_ranges_for(&target_revision)?),
            target_revision,
        };
        drop(state);
        Ok(targets.curves.get(&key).map(|curve| curve.as_ref().clone()))
    };
    if let Some(curve) = cached_curve()? {
        return Ok(curve);
    }
    if !targets.ready_for_query(policy).await? {
        return Ok(history_loading());
    }
    if let Some(curve) = cached_curve()? {
        return Ok(curve);
    }
    let Some(TargetQueryInputs {
        mut opening_windows,
        replay,
        deltas,
        mut carry,
        revision: target_revision,
    }) = targets
        .ready_inputs(
            fees,
            effective_end,
            source_ids,
            None,
            Some(start),
            None,
            plan.clone(),
            policy,
        )
        .await?
    else {
        return Ok(TheoreticalNavTimeline {
            loading: true,
            unavailable_reason: Some("理论净值正在排队，完成后自动更新曲线".into()),
            ..output
        });
    };
    let end = effective_end;
    if strategy_twap {
        output.execution_window_secs = deltas
            .iter()
            .filter(|d| d.slice_ts_us(0) <= end)
            .map(|d| d.execution_model.window_secs())
            .max()
            .unwrap_or(output.execution_window_secs);
    }
    // Exact inventory immediately before start follows from the frozen schedules,
    // without needing old execution prices. Carry lots use the start's mark.
    let stream = strategy_twap && !models.values().any(|m| *m == ExecutionModel::InstantTaker);
    let mut fills = Vec::<(i64, usize, usize)>::new();
    let mut ranges = BTreeMap::new();
    for (index, delta) in deltas.iter().enumerate() {
        if delta.slice_ts_us(0) > end {
            continue;
        }
        if !stream {
            for slice in 0..delta.execution_model.sample_count() {
                let ts = delta.slice_ts_us(slice);
                if ts > end {
                    break;
                }
                fills.push((ts, index, slice));
            }
        }
        if matches!(
            delta.venue.as_str(),
            "binance-futures" | "binance-margin" | "okex-futures" | "okex-margin"
        ) {
            add_range(
                &mut ranges,
                &crate::market_data::market_key(&delta.venue, &delta.symbol)?,
                baseline_open.min(delta.open_ts_us(0)),
                // A warm job may cross a minute boundary. Never fetch beyond
                // the last closed minute actually used by this replay.
                end.max(
                    delta
                        .pricing_end_ts_us()
                        .min(closed_through.unwrap_or(i64::MAX)),
                ),
            );
        }
    }
    carry.retain(|_, qty| clean_zero(*qty) != 0.0);
    for ((_, symbol, venue, _), _) in &carry {
        if matches!(
            venue.as_str(),
            "binance-futures" | "binance-margin" | "okex-futures" | "okex-margin"
        ) {
            add_range(
                &mut ranges,
                &crate::market_data::market_key(venue, symbol)?,
                baseline_open,
                end,
            );
        }
    }
    // Long curves read marks a day at a time. Discard a completed curve if an
    // overlapping candle changed between the first and last read.
    let watched = (!cache_curve).then(|| ranges.clone());
    let warm = warm_ranges(store, ranges).await;
    let watched = watched.map(|ranges| (store.range_revision(&ranges), ranges));
    fills.sort_unstable_by_key(|(ts, delta, slice)| {
        (
            *ts,
            deltas[*delta].received_at_us,
            deltas[*delta].seq,
            *delta,
            *slice,
        )
    });
    let compute_store = store.clone();
    let key = if cache_curve {
        Some(CurveQueryKey {
            execution_models: plan,
            closed_through,
            start,
            end: effective_end,
            max_points,
            sources,
            fees: curve_fees,
            candle_revision: store.range_revision(&price_ranges_for(&target_revision)?),
            target_revision,
        })
    } else {
        None
    };
    let compute_targets = targets.clone();
    let allow_prefix =
        strategy_twap && cache_curve && !matches!(policy, TimelineWait::Initial) && warm.pending;
    output = tokio::task::spawn_blocking(move || {
        let recent = replay.as_ref().is_some_and(|permit| permit.day_theory);
        let _replay = replay;
        let compute = || {
            let work = || {
                replay_timeline(
                    &deltas,
                    carry,
                    (!stream).then_some(fills),
                    &compute_store,
                    start,
                    end,
                    max_points,
                    closed_through.unwrap_or(i64::MAX),
                    allow_prefix,
                    Some(&compute_targets.contributions),
                    &mut output,
                )?;
                for row in &mut output.strategies {
                    if row.twap_minutes.is_empty() {
                        row.opening_twap_minutes = opening_windows
                            .remove(&(row.source_id.clone(), row.binding_name.clone()))
                            .unwrap_or_default();
                    }
                }
                anyhow::Ok(output)
            };
            if recent {
                crate::analysis::run_recent_nav(work)
            } else {
                crate::analysis::run(work)
            }
        };
        if let Some(key) = key {
            compute_targets
                .curves
                .get_or_compute_if(key, compute, |curve| {
                    !curve.loading && !curve.points.is_empty()
                })
                .map(Arc::unwrap_or_clone)
        } else {
            compute()
        }
    })
    .await
    .context("theoretical NAV CPU task failed")??;
    if !output.points.is_empty()
        && watched.is_some_and(|(revision, ranges)| store.range_revision(&ranges) != revision)
    {
        output.points.clear();
        output.strategies.clear();
        output.latest_point_ts_us = None;
        output.sampled = false;
        output.loading = true;
        output.unavailable_reason = Some("分钟行情已更新，正在重新计算理论净值".into());
        return Ok(output);
    }
    if output.points.is_empty() {
        output.loading = warm.pending;
        if warm.pending {
            output.unavailable_reason = Some(format!(
                "分钟 K 线正在后台补齐，完成后自动更新曲线（{} 处缺失）",
                output.missing_price_count
            ));
        } else if !warm.errors.is_empty() {
            output.unavailable_reason = Some(warm.errors.join("; "));
        }
    }
    Ok(output)
}

#[cfg(test)]
fn rebuild_timeline(
    deltas: &[VirtualDelta],
    carry: CarriedInventory,
    fills: Vec<(i64, usize, usize)>,
    store: &KlineStore,
    start: i64,
    end: i64,
    max_points: usize,
    output: &mut TheoreticalNavTimeline,
) -> Result<()> {
    replay_timeline(
        deltas,
        carry,
        Some(fills),
        store,
        start,
        end,
        max_points,
        i64::MAX,
        false,
        None,
        output,
    )
}

fn replay_timeline(
    deltas: &[VirtualDelta],
    mut carry: CarriedInventory,
    fills: Option<Vec<(i64, usize, usize)>>,
    store: &KlineStore,
    start: i64,
    end: i64,
    max_points: usize,
    closed: i64,
    allow_prefix: bool,
    contributions: Option<&contributions::Cache>,
    output: &mut TheoreticalNavTimeline,
) -> Result<()> {
    let started = std::time::Instant::now();
    let stream = fills.is_none();
    let mut fills = fills.unwrap_or_default();
    let mut used_deltas = vec![false; deltas.len()];
    if stream {
        for (used, delta) in used_deltas.iter_mut().zip(deltas) {
            *used = delta.slice_ts_us(0) <= end;
        }
    } else {
        for (_, index, _) in &fills {
            used_deltas[*index] = true;
        }
    }
    let schedules = crate::analysis::run(|| {
        deltas
            .par_iter()
            .zip(&used_deltas)
            .map(|(delta, used)| {
                if *used {
                    delta.schedule(store, closed, allow_prefix)
                } else {
                    Ok(None)
                }
            })
            .collect::<Result<Vec<_>>>()
    })?;
    // Hold every strategy at the first missing minute. A shorter priced
    // window executes only its elapsed fraction of the configured quantity.
    let mut cutoff = end;
    for ((delta, used), schedule) in deltas.iter().zip(&used_deltas).zip(&schedules) {
        if !used {
            continue;
        }
        if let Some(priced) = schedule {
            if priced.minutes() < delta.execution_model.sample_count() {
                let through = delta.open_ts_us(priced.minutes());
                cutoff = cutoff.min(through);
                if through < closed {
                    output.missing_price_count += 1;
                }
            }
        } else if allow_prefix {
            cutoff = cutoff.min((delta.slice_ts_us(0) - 1).div_euclid(MINUTE_US) * MINUTE_US);
        }
    }
    if cutoff <= start && cutoff < end {
        output.missing_price_count = output.missing_price_count.max(1);
        return Ok(());
    }
    if cutoff < end {
        fills.retain(|(ts, _, _)| *ts <= cutoff);
    }
    let end = cutoff;
    for (index, used) in used_deltas.iter().enumerate() {
        if !used {
            continue;
        }
        let Some(priced) = &schedules[index] else {
            output.missing_price_count += 1;
            continue;
        };
        if deltas[index].slice_ts_us(0) > end {
            continue;
        }
        if priced.minutes() < deltas[index].execution_model.sample_count() {
            output.provisional_window_count += 1;
        }
        output.zero_volume_skipped_sample_count += priced.skipped;
        output.zero_volume_fallback_sample_count += priced.fallback;
    }
    let pricing_duration_ms = started.elapsed().as_millis();
    let mut sweep = minute_sweep::MinuteSweep::new(deltas, &schedules);
    if stream {
        used_deltas.fill(false);
        fills = sweep.prepare(start, end, &mut carry, &mut used_deltas)?;
    } else {
        for (_, index, slice) in fills.iter().filter(|(ts, _, _)| *ts < start) {
            if let Some(priced) = &schedules[*index]
                && priced.price(*slice).is_some()
            {
                let delta = &deltas[*index];
                *carry.entry(delta.inventory_key()).or_default() +=
                    priced.quantity(delta.scheduled_quantity(priced), *slice);
            }
        }
        fills.retain(|(ts, index, slice)| {
            *ts >= start
                && schedules[*index]
                    .as_ref()
                    .is_some_and(|p| p.price(*slice).is_some())
        });
        used_deltas.fill(false);
        for (_, index, _) in &fills {
            used_deltas[*index] = true;
        }
    }
    carry.retain(|_, qty| clean_zero(*qty) != 0.0);
    let mut states = BTreeMap::<MarketKey, (SymbolState, VecDeque<FifoLot>)>::new();
    let mut needed = carry
        .keys()
        .filter(|(_, _, venue, _)| crate::market_data::venue_code(venue).is_ok())
        .map(|(_, symbol, venue, _)| crate::market_data::market_key(venue, symbol))
        .collect::<Result<BTreeSet<_>>>()?;
    for (delta, used) in deltas.iter().zip(&used_deltas) {
        if *used && crate::market_data::venue_code(&delta.venue).is_ok() {
            needed.insert(crate::market_data::market_key(&delta.venue, &delta.symbol)?);
        }
    }
    let symbols = needed.into_iter().collect::<Vec<_>>();
    let market_indices = symbols
        .iter()
        .enumerate()
        .map(|(index, symbol)| (symbol.as_str(), index))
        .collect::<BTreeMap<_, _>>();
    let first_minute = start.div_euclid(MINUTE_US);
    let mut closes = close_marks::CloseMarks::new(store, &symbols, start, end)?;
    let initial_scan = closes.scan_time;
    let fifo_started = std::time::Instant::now();
    let opening_count = carry.len();
    for (key, quantity) in carry {
        let price = if matches!(
            key.2.as_str(),
            "binance-futures" | "binance-margin" | "okex-futures" | "okex-margin"
        ) {
            market_indices
                .get(crate::market_data::market_key(&key.2, &key.1)?.as_str())
                .map(|&index| closes.price(index, first_minute))
                .filter(|price| *price > 0.0)
        } else {
            None
        };
        let Some(price) = price else {
            output.missing_price_count += 1;
            continue;
        };
        states.insert(
            key,
            (
                SymbolState {
                    net_quantity: quantity,
                    next_lot_seq: 2,
                    ..Default::default()
                },
                VecDeque::from([FifoLot {
                    seq: 1,
                    quantity,
                    entry_price: price,
                }]),
            ),
        );
    }
    // Without a priced opening position there is no valid prefix.
    if allow_prefix && states.len() != opening_count {
        return Ok(());
    }
    // Intern market identities once. Preserve the original BTreeMap summation
    // order and every FIFO operation, without allocating/looking up three
    // strings for each virtual fill and each market at every sample.
    for (delta, used) in deltas.iter().zip(&used_deltas) {
        if *used {
            states.entry(delta.inventory_key()).or_insert_with(|| {
                (
                    SymbolState {
                        next_lot_seq: 1,
                        ..Default::default()
                    },
                    VecDeque::new(),
                )
            });
        }
    }
    let state_indices = states
        .keys()
        .cloned()
        .enumerate()
        .map(|(index, key)| (key, index))
        .collect::<BTreeMap<_, _>>();
    let state_by_delta = deltas
        .iter()
        .zip(used_deltas)
        .map(|(delta, used)| {
            if used {
                state_indices[&delta.inventory_key()]
            } else {
                usize::MAX
            }
        })
        .collect::<Vec<_>>();
    let symbol_count = symbols.len();
    let mut strategies = Vec::<StrategyNav>::new();
    let mut strategy_indices = BTreeMap::new();
    let mut states = states
        .into_iter()
        .map(|((source, symbol, venue, binding), (state, lots))| {
            let strategy = binding.map(|binding| {
                *strategy_indices
                    .entry((source.clone(), binding.clone()))
                    .or_insert_with(|| {
                        strategies.push(StrategyNav {
                            source_id: source,
                            binding_name: binding,
                            ..Default::default()
                        });
                        strategies.len() - 1
                    })
            });
            let market = crate::market_data::market_key(&venue, &symbol)?;
            let inventory = Inventory::new(&lots);
            Ok((
                state,
                lots,
                market_indices[market.as_str()],
                inventory,
                strategy,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    for (delta, &index) in deltas.iter().zip(&state_by_delta) {
        if index != usize::MAX
            && let Some(row) = states[index].4
        {
            strategies[row]
                .twap_minutes
                .insert(delta.execution_model.sample_count());
        }
    }
    let mut mark_minute = None;
    let mut marks = vec![0.0; symbols.len()];
    let ticks = theoretical_ticks(start, end, &fills);
    let point_count = ticks.clone().count();
    let mut cursor = 0;
    let mut virtual_slice_count = 0usize;
    let mut blocks = contributions
        .filter(|cache| {
            stream
                && states.len() <= 512
                && deltas.len() <= 65_536
                && (end - start <= crate::kline::DAY_US
                    || (end - start <= 30 * crate::kline::DAY_US && cache.covers(deltas)))
                && output.missing_price_count == 0
                && states.iter().all(|s| s.4.is_some())
                && deltas
                    .iter()
                    .all(|d| matches!(d.execution_model, ExecutionModel::StrategyTwap(1..=60)))
        })
        .map(|cache| {
            contributions::Replay::new(
                cache,
                deltas,
                &schedules,
                &state_by_delta,
                states.len(),
                start,
                end,
            )
        });
    let points = ticks
        .map(|ts| -> Result<Option<TheoreticalNavPoint>> {
            if let Some(replay) = &mut blocks {
                replay.advance(ts, &mut states, &mut virtual_slice_count)?;
            }
            let mut apply = |index: usize, quantity: f64, price: f64| -> Result<()> {
                virtual_slice_count += 1;
                let delta = &deltas[index];
                let (state, lots, _, inventory, _) = &mut states[state_by_delta[index]];
                *state = apply_fill(*state, lots, inventory, quantity, price, delta.fee_rate)?;
                Ok(())
            };
            if stream && blocks.is_none() {
                sweep.visit(ts, apply)?;
            } else if !stream {
                while cursor < fills.len() && fills[cursor].0 <= ts {
                    let (_, index, slice) = fills[cursor];
                    cursor += 1;
                    let priced = schedules[index]
                        .as_ref()
                        .context("missing execution schedule")?;
                    let price = priced
                        .price(slice)
                        .context("scheduled minute has no price")?;
                    apply(
                        index,
                        priced.quantity(deltas[index].scheduled_quantity(priced), slice),
                        price,
                    )?;
                }
            }
            let minute = ts.div_euclid(MINUTE_US);
            if mark_minute != Some(minute) {
                closes.load(minute)?;
                for (index, mark) in marks.iter_mut().enumerate() {
                    *mark = closes.price(index, minute);
                }
                mark_minute = Some(minute);
            }
            let mut point = TheoreticalNavPoint {
                ts_us: ts,
                ..Default::default()
            };
            for row in &mut strategies {
                row.points.push(point);
            }
            for (i, (state, lots, market, inventory, strategy)) in states.iter().enumerate() {
                let (gross, fee) = if let Some(replay) = &blocks {
                    let Some(pair) = replay.value(i, ts, marks[*market])? else {
                        output.missing_price_count += 1;
                        return Ok(None);
                    };
                    pair
                } else {
                    let floating = if lots.is_empty() {
                        0.0
                    } else if marks[*market] > 0.0 {
                        inventory.floating(marks[*market])?
                    } else {
                        output.missing_price_count += 1;
                        return Ok(None);
                    };
                    (
                        state.realized_pnl_before_fee_quote + floating,
                        state.estimated_trading_fee_quote,
                    )
                };
                let target = if let Some(index) = strategy {
                    strategies[*index].points.last_mut().unwrap()
                } else {
                    &mut point
                };
                target.nav_change_before_fee_quote += gross;
                target.estimated_trading_fee_quote += fee;
            }
            for row in &mut strategies {
                let contribution = row.points.last_mut().unwrap();
                if ts == start && start < end {
                    *contribution = TheoreticalNavPoint {
                        ts_us: ts,
                        ..Default::default()
                    };
                }
                contribution.nav_change_after_fee_quote = contribution.nav_change_before_fee_quote
                    - contribution.estimated_trading_fee_quote;
                point.nav_change_before_fee_quote += contribution.nav_change_before_fee_quote;
                point.estimated_trading_fee_quote += contribution.estimated_trading_fee_quote;
            }
            point.nav_change_after_fee_quote =
                point.nav_change_before_fee_quote - point.estimated_trading_fee_quote;
            // Match factual NAV's pre-fill zero baseline at a normal window start.
            // Slices exactly at start still belong to this window: the FIFO state
            // above keeps their quantity, PnL and fees for every subsequent point.
            if ts == start && start < end {
                point = TheoreticalNavPoint {
                    ts_us: ts,
                    ..Default::default()
                };
            }
            Ok(Some(point))
        })
        .map_while(Result::transpose);
    // A missing holding mark stops all strategies at the same preceding tick.
    // Only a pending short browser query needs to resample a shortened axis.
    if allow_prefix {
        let complete = points.collect::<Result<Vec<_>>>()?;
        let count = complete.len();
        output.points = sample_theoretical_points(complete.into_iter().map(Ok), count, max_points)?;
        output.sampled = count > max_points;
    } else {
        output.points = sample_theoretical_points(points, point_count, max_points)?;
        output.sampled = point_count > max_points;
    }
    output.legacy_fee_delta_count = deltas
        .iter()
        .zip(&state_by_delta)
        .filter(|(delta, index)| delta.legacy_fee && **index != usize::MAX)
        .count();
    if output.missing_price_count > 0 && (!allow_prefix || output.points.len() < 2) {
        output.points.clear();
        output.sampled = false;
        output.unavailable_reason = Some(format!(
            "分钟行情尚未补齐或币对不受支持（{} 处缺失），理论净值暂不可用",
            output.missing_price_count
        ));
    } else {
        // Reuse the account's sampled axis so contributions remain additive
        // even when individual extrema would select different timestamps.
        for row in &mut strategies {
            let mut axis = output.points.iter().peekable();
            row.points
                .retain(|p| axis.next_if(|sample| sample.ts_us == p.ts_us).is_some());
            row.points.shrink_to_fit();
        }
        output.strategies = strategies;
        output.latest_point_ts_us = output.points.last().map(|point| point.ts_us);
        if output.missing_price_count > 0 {
            output.loading = true;
            output.unavailable_reason =
                Some("已显示连续完整区间，后续分钟行情正在补齐，完成后自动更新".into());
        }
    }
    tracing::info!(
        delta_count = deltas.len(),
        virtual_slice_count,
        reused_blocks = blocks.as_ref().map_or(0, |b| b.hits),
        computed_blocks = blocks.as_ref().map_or(0, |b| b.misses),
        symbol_count,
        pricing_duration_ms,
        mark_scan_duration_ms = closes.scan_time.as_millis(),
        close_buffer_bytes = closes.buffer_bytes(),
        fifo_curve_duration_ms = fifo_started
            .elapsed()
            .saturating_sub(closes.scan_time - initial_scan)
            .as_millis(),
        duration_ms = started.elapsed().as_millis(),
        "computed theoretical NAV curve"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct FifoLot {
    seq: i64,
    quantity: f64,
    entry_price: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct SymbolState {
    net_quantity: f64,
    realized_pnl_before_fee_quote: f64,
    estimated_trading_fee_quote: f64,
    next_lot_seq: i64,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
struct AppliedFill {
    lots: VecDeque<FifoLot>,
    net_quantity: f64,
    realized_pnl_before_fee_quote: f64,
    fee_quote: f64,
    cumulative_fee_quote: f64,
    floating_pnl_quote: f64,
    nav_before_fee_quote: f64,
    nav_after_fee_quote: f64,
    next_lot_seq: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct LatestTargets {
    pub(crate) position_strategy_name: String,
    pub(crate) venue: String,
    pub(crate) targets: BTreeMap<String, f64>,
    pub(crate) received_at_us: i64,
    pub(crate) update_seq: u32,
}

pub(crate) fn normalized_scaled_targets(
    message: &PositionUpdateMsg,
    shares: f64,
) -> Result<BTreeMap<String, f64>> {
    let mut targets = BTreeMap::new();
    for (symbol, target) in &message.strategy.targets {
        let quantity = clean_zero(target.qty * shares);
        if !quantity.is_finite() {
            bail!("theoretical target scaling overflowed");
        }
        if quantity != 0.0 {
            targets.insert(symbol.clone(), quantity);
        }
    }
    Ok(targets)
}

pub(crate) fn target_positions_changed(
    previous: Option<&LatestTargets>,
    next: &LatestTargets,
) -> bool {
    previous.is_none_or(|previous| {
        previous.venue != next.venue || !target_maps_equal(&previous.targets, &next.targets)
    })
}

fn target_maps_equal(left: &BTreeMap<String, f64>, right: &BTreeMap<String, f64>) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|((left_key, &a), (right_key, &b))| {
                left_key == right_key && quantities_equal(a, b, a.abs())
            })
}

// Both target maps are already ordered. Merge once, allocating keys only for
// changed symbols, including symbols removed by an empty replacement vector.
fn changed_targets<'a>(
    previous: Option<&'a LatestTargets>,
    next: &'a LatestTargets,
) -> impl Iterator<Item = (String, f64)> + 'a {
    use itertools::{EitherOrBoth, Itertools};
    previous
        .into_iter()
        .flat_map(|p| &p.targets)
        .merge_join_by(&next.targets, |a, b| a.0.cmp(b.0))
        .filter_map(|pair| {
            let (symbol, before, after) = match pair {
                EitherOrBoth::Left((s, &v)) => (s, v, 0.),
                EitherOrBoth::Right((s, &v)) => (s, 0., v),
                EitherOrBoth::Both((s, &a), (_, &b)) => (s, a, b),
            };
            (!quantities_equal(before, after, before.abs()))
                .then(|| (symbol.clone(), clean_zero(after - before)))
        })
}

pub(crate) fn target_deltas(
    previous: Option<&LatestTargets>,
    next: &LatestTargets,
) -> BTreeMap<String, f64> {
    changed_targets(previous, next).collect()
}

#[cfg(test)]
fn apply_fifo_fill(
    lots: VecDeque<FifoLot>,
    fill_quantity: f64,
    fill_price: f64,
    next_lot_seq: i64,
) -> Result<(VecDeque<FifoLot>, f64, i64)> {
    apply_fifo_fill_with_inventory(
        lots,
        fill_quantity,
        fill_price,
        next_lot_seq,
        None,
        clean_zero,
    )
}

fn apply_fifo_fill_with_inventory(
    mut lots: VecDeque<FifoLot>,
    fill_quantity: f64,
    fill_price: f64,
    mut next_lot_seq: i64,
    mut inventory: Option<&mut Inventory>,
    mut clean: impl FnMut(f64) -> f64,
) -> Result<(VecDeque<FifoLot>, f64, i64)> {
    if !fill_quantity.is_finite() || !fill_price.is_finite() || fill_price <= 0.0 {
        bail!("invalid theoretical FIFO fill");
    }
    let mut remaining = clean(fill_quantity);
    let mut realized = 0.0;
    while remaining.abs() > ZERO_EPSILON {
        let Some(front) = lots.front_mut() else {
            break;
        };
        if front.quantity.signum() == remaining.signum() {
            break;
        }
        let matched = front.quantity.abs().min(remaining.abs());
        realized += if front.quantity > 0.0 {
            matched * (fill_price - front.entry_price)
        } else {
            matched * (front.entry_price - fill_price)
        };
        let direction = remaining.signum();
        let previous = front.quantity;
        front.quantity = clean(previous + direction * matched);
        if let Some(inventory) = inventory.as_deref_mut() {
            inventory.replace(previous, front.quantity, front.entry_price);
        }
        remaining = clean(remaining - direction * matched);
        if front.quantity == 0.0 {
            lots.pop_front();
        }
    }
    if lots.is_empty()
        && let Some(inventory) = inventory.as_deref_mut()
    {
        inventory.clear();
    }
    if remaining.abs() > ZERO_EPSILON {
        lots.push_back(FifoLot {
            seq: next_lot_seq,
            quantity: remaining,
            entry_price: fill_price,
        });
        if let Some(inventory) = inventory {
            inventory.replace(0.0, remaining, fill_price);
        }
        next_lot_seq = next_lot_seq
            .checked_add(1)
            .context("theoretical FIFO lot sequence overflowed")?;
    }
    if !realized.is_finite() {
        bail!("theoretical FIFO realized PnL overflowed");
    }
    Ok((lots, clean(realized), next_lot_seq))
}

fn apply_fill(
    state: SymbolState,
    lots: &mut VecDeque<FifoLot>,
    inventory: &mut Inventory,
    fill_quantity: f64,
    fill_price: f64,
    fee_rate: f64,
) -> Result<SymbolState> {
    apply_checked(
        state,
        lots,
        inventory,
        fill_quantity,
        fill_price,
        fee_rate,
        clean_zero,
    )
}

fn apply_checked(
    state: SymbolState,
    lots: &mut VecDeque<FifoLot>,
    inventory: &mut Inventory,
    fill_quantity: f64,
    fill_price: f64,
    fee_rate: f64,
    mut clean: impl FnMut(f64) -> f64,
) -> Result<SymbolState> {
    ensure!(fee_rate.is_finite(), "invalid theoretical fee rate");
    let (next_lots, realized_increment, next_lot_seq) = apply_fifo_fill_with_inventory(
        std::mem::take(lots),
        fill_quantity,
        fill_price,
        state.next_lot_seq,
        Some(inventory),
        &mut clean,
    )?;
    *lots = next_lots;
    let net_quantity = clean(inventory.raw_quantity());
    let expected_net = clean(state.net_quantity + fill_quantity);
    let scale = state
        .net_quantity
        .abs()
        .max(fill_quantity.abs())
        .max(net_quantity.abs());
    ensure!(
        quantities_equal(net_quantity, expected_net, scale),
        "theoretical FIFO quantity diverged: fifo={net_quantity} expected={expected_net}"
    );
    let realized = clean(state.realized_pnl_before_fee_quote + realized_increment);
    let fee_quote = fill_quantity.abs() * fill_price * fee_rate;
    let cumulative_fee = clean(state.estimated_trading_fee_quote + fee_quote);
    // Preserve finite-value validation of the old fill-price valuation, without
    // scanning all remaining lots for an intermediate value the chart discards.
    let nav_before = clean(realized + inventory.floating(fill_price)?);
    let nav_after = clean(nav_before - cumulative_fee);
    ensure!(
        [
            net_quantity,
            realized,
            fee_quote,
            cumulative_fee,
            nav_before,
            nav_after
        ]
        .into_iter()
        .all(f64::is_finite),
        "theoretical NAV overflowed"
    );
    Ok(SymbolState {
        net_quantity,
        realized_pnl_before_fee_quote: realized,
        estimated_trading_fee_quote: cumulative_fee,
        next_lot_seq,
    })
}

#[cfg(test)]
fn evaluate_fill(
    state: SymbolState,
    lots: VecDeque<FifoLot>,
    fill_quantity: f64,
    fill_price: f64,
    fee_rate: f64,
) -> Result<AppliedFill> {
    if !fee_rate.is_finite() {
        bail!("invalid theoretical fee rate");
    }
    let (lots, realized_increment, next_lot_seq) =
        apply_fifo_fill(lots, fill_quantity, fill_price, state.next_lot_seq)?;
    let net_quantity = clean_zero(lots.iter().map(|lot| lot.quantity).sum());
    let expected_net = clean_zero(state.net_quantity + fill_quantity);
    let comparison_scale = state
        .net_quantity
        .abs()
        .max(fill_quantity.abs())
        .max(net_quantity.abs());
    if !quantities_equal(net_quantity, expected_net, comparison_scale) {
        bail!("theoretical FIFO quantity diverged: fifo={net_quantity} expected={expected_net}");
    }
    let realized = clean_zero(state.realized_pnl_before_fee_quote + realized_increment);
    let fee_quote = fill_quantity.abs() * fill_price * fee_rate;
    let cumulative_fee = clean_zero(state.estimated_trading_fee_quote + fee_quote);
    let floating = floating_pnl_at_mark(&lots, fill_price)?;
    let nav_before = clean_zero(realized + floating);
    let nav_after = clean_zero(nav_before - cumulative_fee);
    if ![
        net_quantity,
        realized,
        fee_quote,
        cumulative_fee,
        floating,
        nav_before,
        nav_after,
    ]
    .into_iter()
    .all(f64::is_finite)
    {
        bail!("theoretical NAV overflowed");
    }
    Ok(AppliedFill {
        lots,
        net_quantity,
        realized_pnl_before_fee_quote: realized,
        fee_quote,
        cumulative_fee_quote: cumulative_fee,
        floating_pnl_quote: floating,
        nav_before_fee_quote: nav_before,
        nav_after_fee_quote: nav_after,
        next_lot_seq,
    })
}

#[cfg(test)]
fn floating_pnl_at_mark(lots: &VecDeque<FifoLot>, mark_price: f64) -> Result<f64> {
    if !mark_price.is_finite() || mark_price <= 0.0 {
        bail!("invalid theoretical mark price");
    }
    let floating = clean_zero(
        lots.iter()
            .map(|lot| lot.quantity * (mark_price - lot.entry_price))
            .sum(),
    );
    if !floating.is_finite() {
        bail!("theoretical floating PnL overflowed");
    }
    Ok(floating)
}

// Merge the already time-ordered fills with fixed ticks, including both endpoints.
// Cloning this iterator copies only the cursors, so the sampling pass can count
// its buckets without allocating one timestamp or one NAV point per fill.
fn theoretical_ticks(
    start: i64,
    end: i64,
    fills: &[(i64, usize, usize)],
) -> impl Iterator<Item = i64> + Clone + '_ {
    let interval = 15 * MINUTE_US;
    let mut grid = (start.div_euclid(interval) + 1) * interval;
    let mut cursor = 0;
    let mut next = Some(start);
    std::iter::from_fn(move || {
        let ts = next?;
        while cursor < fills.len() && fills[cursor].0 <= ts {
            cursor += 1;
        }
        if grid == ts {
            grid += interval;
        }
        next = (ts < end).then(|| {
            grid.min(end)
                .min(fills.get(cursor).map_or(end, |fill| fill.0))
        });
        Some(ts)
    })
}

fn sample_theoretical_points(
    points: impl Iterator<Item = Result<TheoreticalNavPoint>>,
    count: usize,
    max_points: usize,
) -> Result<Vec<TheoreticalNavPoint>> {
    if count <= max_points || max_points < 6 {
        return points.collect();
    }
    let bucket_size = (count - 2).div_ceil((max_points - 2) / 4);
    const VALUES: [fn(&TheoreticalNavPoint) -> f64; 2] = [
        |p| p.nav_change_before_fee_quote,
        |p| p.nav_change_after_fee_quote,
    ];
    let mut sampled = Vec::with_capacity(max_points);
    let mut extrema = None;
    for (index, point) in points.enumerate() {
        let point = point?;
        if index == 0 || index == count - 1 {
            sampled.push(point);
            continue;
        }
        let rows = extrema.get_or_insert([point; 4]);
        for (pair, value) in rows.chunks_exact_mut(2).zip(VALUES) {
            if value(&point) < value(&pair[0]) {
                pair[0] = point;
            }
            if value(&point).partial_cmp(&value(&pair[1])) != Some(std::cmp::Ordering::Less) {
                pair[1] = point;
            }
        }
        if index % bucket_size == 0 || index == count - 2 {
            rows.sort_unstable_by_key(|row| row.ts_us);
            for row in *rows {
                push_or_replace_point(&mut sampled, row);
            }
            extrema = None;
        }
    }
    Ok(sampled)
}

fn push_or_replace_point(points: &mut Vec<TheoreticalNavPoint>, point: TheoreticalNavPoint) {
    if let Some(last) = points.last_mut()
        && last.ts_us == point.ts_us
    {
        *last = point;
    } else {
        points.push(point);
    }
}

// Frozen batch sampler for equivalence tests.
#[cfg(test)]
fn downsample_points(
    points: Vec<TheoreticalNavPoint>,
    max_points: usize,
) -> Vec<TheoreticalNavPoint> {
    if points.len() <= max_points || max_points < 6 {
        return points;
    }
    let interior = &points[1..points.len() - 1];
    let bucket_count = ((max_points - 2) / 4).max(1);
    let bucket_size = interior.len().div_ceil(bucket_count);
    let mut sampled = Vec::with_capacity(max_points);
    sampled.push(points[0]);
    for bucket in interior.chunks(bucket_size) {
        let mut extrema = Vec::with_capacity(4);
        for selector in [
            |point: &TheoreticalNavPoint| point.nav_change_before_fee_quote,
            |point: &TheoreticalNavPoint| point.nav_change_after_fee_quote,
        ] {
            if let Some(row) = bucket.iter().min_by(|left, right| {
                selector(left)
                    .partial_cmp(&selector(right))
                    .unwrap_or(std::cmp::Ordering::Equal)
            }) {
                extrema.push(*row);
            }
            if let Some(row) = bucket.iter().max_by(|left, right| {
                selector(left)
                    .partial_cmp(&selector(right))
                    .unwrap_or(std::cmp::Ordering::Equal)
            }) {
                extrema.push(*row);
            }
        }
        extrema.sort_by_key(|row| row.ts_us);
        extrema.dedup_by_key(|row| row.ts_us);
        sampled.extend(extrema);
    }
    sampled.push(*points.last().expect("non-empty theoretical NAV points"));
    sampled
}

pub(crate) fn clean_zero(value: f64) -> f64 {
    if value.abs() <= ZERO_EPSILON {
        0.0
    } else {
        value
    }
}

fn quantities_equal(left: f64, right: f64, scale_hint: f64) -> bool {
    let scale = left.abs().max(right.abs()).max(scale_hint.abs()).max(1.0);
    (left - right).abs() <= ZERO_EPSILON * scale
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn theoretical_index_and_curve_wait_for_the_history_replay_budget() {
        use std::time::Duration;

        let dir = tempfile::TempDir::new().unwrap();
        let db = crate::manager_db::ManagerDb::open(dir.path()).unwrap();
        let archive = Arc::new(PositionArchive::open(db).unwrap());
        let config = toml::from_str(include_str!("../config/cta-manager.example.toml")).unwrap();
        let cache = TheoreticalTargetCache::new(Arc::new(config), archive);

        let replay = crate::nav::daily::replay_lock_async().await;
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                cache.ready_for_query(TimelineWait::Initial)
            )
            .await
            .is_err()
        );
        assert!(cache.status().loading);
        assert!(!cache.status().ready);
        let models = ExecutionModels::from([("one".to_owned(), ExecutionModel::StrategyTwap(60))]);
        assert!(matches!(
            TimelineWait::browser(false, &models),
            TimelineWait::Browser
        ));
        assert!(matches!(
            TimelineWait::browser(
                true,
                &ExecutionModels::from([("one".to_owned(), ExecutionModel::Twap5m)])
            ),
            TimelineWait::Browser
        ));
        let queued = TimelineWait::browser(true, &models);
        let deadline = queued.deadline();
        assert!(deadline > tokio::time::Instant::now() + Duration::from_secs(50));
        // No long wait during the initial index rebuild, even for a standalone overlay.
        assert!(
            !tokio::time::timeout(Duration::from_millis(100), cache.ready_for_query(queued))
                .await
                .unwrap()
                .unwrap()
        );
        assert_eq!(queued.deadline(), deadline);
        drop(replay);
        assert!(cache.ready_for_query(TimelineWait::Initial).await.unwrap());

        let end = now_us();
        let query = || {
            cache.query_inputs(
                BTreeMap::new(),
                end,
                &[],
                None,
                Some(end - MINUTE_US),
                None,
                BTreeMap::new(),
            )
        };
        let replay = crate::nav::daily::replay_lock_async().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), query())
                .await
                .is_err()
        );
        // Time spent on the index comes out of the same queue deadline.
        let expired = TimelineWait::QueuedUntil(tokio::time::Instant::now());
        assert!(
            cache
                .ready_inputs(
                    BTreeMap::new(),
                    end,
                    &[],
                    None,
                    Some(end - MINUTE_US),
                    None,
                    BTreeMap::new().into(),
                    expired
                )
                .await
                .unwrap()
                .is_none()
        );
        drop(replay);
        assert!(query().await.unwrap().is_some());
    }

    #[test]
    fn archived_proxy_targets_keep_account_units_signals_and_isolation() {
        let dir = tempfile::TempDir::new().unwrap();
        let archive =
            PositionArchive::open(crate::manager_db::ManagerDb::open(dir.path()).unwrap()).unwrap();
        let mut config: AppConfig =
            toml::from_str(include_str!("../config/cta-manager.example.toml")).unwrap();
        let original_id = config.sources[0].id.clone();
        let mut bybit = config.sources[0].clone();
        bybit.id = "proxy_bybit".into();
        bybit.venue = "bybit-futures".into();
        config.sources.push(bybit);
        let strategy = crate::strategy_catalog::PositionStrategy {
            strategy_name: "shared".into(),
            targets: serde_json::from_value(
                serde_json::json!({"1000PEPEUSDT":{"qty":2,"signal":-1},"MISSINGUSDT":3}),
            )
            .unwrap(),
            symbol_order_strategy_overrides: BTreeMap::new(),
            paced_twap_minutes: None,
            updated_at_us: 1,
        };
        let original = crate::position_archive::published_account(&original_id, "shared", 3.0);
        let mut projected =
            crate::position_archive::published_account("proxy_bybit", "shared", 4.0);
        projected.target_projection = Some(serde_json::from_value(serde_json::json!({
            "rules_fetched_at_us":1,
            "targets":{"PEPEUSDT":{"qty":8000,"signal":-1}},
            "matched":{"1000PEPEUSDT":{"symbol":"PEPEUSDT","source_contract_multiplier":1000,"target_contract_multiplier":1,"quantity_multiplier":1000}},
            "filtered":{"MISSINGUSDT":"symbol absent from Bybit cache"}
        })).unwrap());
        archive
            .append(
                100,
                &strategy,
                Vec::new(),
                vec![original.clone(), projected.clone()],
            )
            .unwrap();
        let message = archive.latest().unwrap().unwrap();
        assert_eq!(message.strategy, strategy);
        assert_eq!(message.published_accounts[1], projected);
        let mut state = TargetCacheState::default();
        ingest_target(&config, &mut state, &message).unwrap();
        let original_deltas: Vec<_> = state
            .deltas
            .iter()
            .filter(|(d, _)| d.terms.market.0 == original_id)
            .collect();
        assert_eq!(original_deltas.len(), 2);
        assert_eq!(original_deltas[0].0.terms.market.1, "1000PEPEUSDT");
        assert_eq!(original_deltas[0].0.delta_qty, 6.0);
        let bybit_deltas: Vec<_> = state
            .deltas
            .iter()
            .filter(|(d, _)| d.terms.market.0 == "proxy_bybit")
            .collect();
        assert_eq!(bybit_deltas.len(), 1);
        assert_eq!(bybit_deltas[0].0.terms.market.1, "PEPEUSDT");
        assert_eq!(bybit_deltas[0].0.terms.market.2, "bybit-futures");
        assert_eq!(bybit_deltas[0].0.delta_qty, 8000.0); // shares are already frozen
        assert_eq!(bybit_deltas[0].1.target_signal, -1);
        projected
            .target_projection
            .as_mut()
            .unwrap()
            .targets
            .clear();
        archive
            .append(200, &strategy, Vec::new(), vec![original, projected])
            .unwrap();
        ingest_target(&config, &mut state, &archive.latest().unwrap().unwrap()).unwrap();
        assert_eq!(state.deltas.len(), 4);
        assert_eq!(state.deltas[3].delta_qty, -8000.0);
    }

    #[test]
    fn index_shares_exact_archived_terms_and_releases_them_with_the_final_row() {
        let config: AppConfig =
            toml::from_str(include_str!("../config/cta-manager.example.toml")).unwrap();
        let (_dir, store, start, _) = cached_market();
        let id = &config.sources[0].id;
        let symbol = "BTCUSDT";
        let strategy = crate::strategy_catalog::PositionStrategy {
            strategy_name: "alpha".into(),
            targets: BTreeMap::from([(
                symbol.into(),
                crate::order_config::TargetPosition {
                    qty: 1.0,
                    signal: -1,
                    clear: false,
                },
            )]),
            symbol_order_strategy_overrides: BTreeMap::new(),
            paced_twap_minutes: None,
            updated_at_us: 1,
        };
        let mut account = crate::position_archive::published_account(id, "binding", 1.0);
        account.taker_fee_rate = Some(-0.0002);
        let mut msg = PositionUpdateMsg::from_strategy(1, 0, strategy, vec![], vec![account]);
        let mut state = TargetCacheState::default();
        let rates = BTreeMap::from([(id.clone(), TheoreticalFeeRates::from(0.001))]);
        let archived = [Some(-0.0), Some(0.0), Some(-0.0), None];
        for (i, fee) in archived.into_iter().enumerate() {
            msg.received_at_us = start + i as i64;
            msg.strategy.targets.get_mut(symbol).unwrap().qty = (i + 1) as f64;
            msg.published_accounts[0].theoretical_fee_rate = fee;
            ingest_target(&config, &mut state, &msg).unwrap();
        }
        assert_eq!(state.delta_terms.len(), 3);
        assert!(Arc::ptr_eq(&state.deltas[0].terms, &state.deltas[2].terms));
        for ((delta, flags), fee) in state.deltas.iter().zip(archived) {
            let projected = delta
                .for_query(flags, ExecutionModel::Twap5m, &rates)
                .unwrap();
            assert_eq!(projected.fee_rate.to_bits(), fee.unwrap_or(0.001).to_bits());
            assert_eq!(projected.legacy_fee, fee.is_none());
            assert_eq!(projected.delta_qty, 1.0);
        }
        let deltas = state
            .deltas
            .iter()
            .map(|(row, flags)| row.for_query(flags, ExecutionModel::InstantTaker, &rates))
            .collect::<Result<Vec<_>>>()
            .unwrap();
        let fills = deltas
            .iter()
            .enumerate()
            .map(|(i, row)| (row.received_at_us, i, 0))
            .collect();
        let mut curve = TheoreticalNavTimeline::default();
        rebuild_timeline(
            &deltas,
            Default::default(),
            fills,
            &store,
            start,
            start + MINUTE_US,
            100,
            &mut curve,
        )
        .unwrap();
        // Four unit fills at 100, marked at 105, with the frozen taker rebate.
        let final_point = curve.points.last().unwrap();
        assert_eq!(final_point.nav_change_before_fee_quote, 20.0);
        assert!((final_point.estimated_trading_fee_quote + 0.08).abs() < 1e-12);
        assert!((final_point.nav_change_after_fee_quote - 20.08).abs() < 1e-12);
        for (offset, remaining_terms) in [(1, 3), (2, 2), (3, 1), (4, 0)] {
            state.retire_before((start + offset, 0)).unwrap();
            assert_eq!(state.delta_terms.len(), remaining_terms);
        }
        assert_eq!(state.markets.values().next().unwrap().base_quantity, 4.0);
    }

    #[tokio::test]
    async fn quote_fees_freeze_per_symbol_and_preserve_old_archived_rates() {
        let dir = tempfile::TempDir::new().unwrap();
        let archive = Arc::new(
            PositionArchive::open(crate::manager_db::ManagerDb::open(dir.path()).unwrap()).unwrap(),
        );
        let config: AppConfig =
            toml::from_str(include_str!("../config/cta-manager.example.toml")).unwrap();
        let source = config.sources[0].id.clone();
        let cache = TheoreticalTargetCache::new(Arc::new(config), archive.clone());
        let mut strategy = crate::strategy_catalog::PositionStrategy {
            strategy_name: "mixed".into(),
            targets: ["BTCUSDT", "BTCUSDC"]
                .into_iter()
                .map(|symbol| {
                    (
                        symbol.into(),
                        crate::order_config::TargetPosition {
                            clear: false,
                            qty: 1.0,
                            signal: 0,
                        },
                    )
                })
                .collect(),
            symbol_order_strategy_overrides: BTreeMap::new(),
            paced_twap_minutes: None,
            updated_at_us: 1,
        };
        let mut account = crate::position_archive::published_account(&source, "mixed", 1.0);
        account.theoretical_fee_rate = Some(0.0004);
        archive
            .append(100, &strategy, Vec::new(), vec![account.clone()])
            .unwrap();
        account.set_theoretical_fees(Some(TheoreticalFeeRates {
            default: 0.0004,
            taker_default: 0.0005,
            taker_by_quote: BTreeMap::from([("USDC".into(), 0.0002)]),
            by_quote: BTreeMap::from([("USDC".into(), 0.0000825)]),
        }));
        for target in strategy.targets.values_mut() {
            target.qty = 2.0;
        }
        archive
            .append(200, &strategy, Vec::new(), vec![account])
            .unwrap();
        // A legacy message with no frozen fees follows the current per-quote fallback.
        for target in strategy.targets.values_mut() {
            target.qty = 3.0;
        }
        archive
            .append(
                300,
                &strategy,
                Vec::new(),
                vec![crate::position_archive::published_account(
                    &source, "mixed", 1.0,
                )],
            )
            .unwrap();
        let fees = BTreeMap::from([(
            source.clone(),
            TheoreticalFeeRates {
                default: 0.0007,
                taker_default: 0.0009,
                taker_by_quote: BTreeMap::from([("USDC".into(), 0.0003)]),
                by_quote: BTreeMap::from([("USDC".into(), -0.0001)]),
            },
        )]);
        let deltas = cache
            .query(fees.clone(), 300, std::slice::from_ref(&source), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(deltas.len(), 6);
        for delta in deltas {
            let expected = match (delta.received_at_us, delta.symbol.as_str()) {
                (100, _) | (200, "BTCUSDT") => 0.0004,
                (200, "BTCUSDC") => 0.0000825,
                (300, "BTCUSDC") => -0.0001,
                (300, "BTCUSDT") => 0.0007,
                _ => panic!("unexpected delta"),
            };
            assert_eq!(delta.fee_rate, expected);
            assert_eq!(delta.legacy_fee, delta.received_at_us == 300);
        }
        let TargetQueryInputs { deltas: taker, .. } = cache
            .query_inputs(
                fees,
                300,
                std::slice::from_ref(&source),
                None,
                None,
                None,
                BTreeMap::from([(source.clone(), ExecutionModel::InstantTaker)]),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(taker.len(), 6);
        for delta in taker {
            let expected = match (delta.received_at_us, delta.symbol.as_str()) {
                (200, "BTCUSDT") => 0.0005,
                (200, "BTCUSDC") => 0.0002,
                (_, "BTCUSDT") => 0.0009,
                (_, "BTCUSDC") => 0.0003,
                _ => unreachable!(),
            };
            assert_eq!(delta.fee_rate, expected);
            assert_eq!(delta.legacy_fee, delta.received_at_us != 200);
        }
    }

    #[tokio::test]
    async fn target_cache_coalesces_reads_keeps_fee_and_source_identity_and_resumes_same_timestamp()
    {
        let dir = tempfile::TempDir::new().unwrap();
        let archive = Arc::new(
            PositionArchive::open(crate::manager_db::ManagerDb::open(dir.path()).unwrap()).unwrap(),
        );
        let mut config: AppConfig =
            toml::from_str(include_str!("../config/cta-manager.example.toml")).unwrap();
        config.sources[1].enabled = true;
        let first_source = config.sources[0].id.clone();
        let second_source = config.sources[1].id.clone();
        let config = Arc::new(config);
        let cache = TheoreticalTargetCache::new(config.clone(), archive.clone());
        let mut strategy = crate::strategy_catalog::PositionStrategy {
            strategy_name: "alpha".into(),
            targets: BTreeMap::from([(
                "BTCUSDT".into(),
                crate::order_config::TargetPosition {
                    clear: false,
                    qty: 1.0,
                    signal: -1,
                },
            )]),
            symbol_order_strategy_overrides: BTreeMap::new(),
            paced_twap_minutes: None,
            updated_at_us: 1,
        };
        let a = crate::position_archive::published_account(&first_source, "alpha", 2.0);
        let mut b = crate::position_archive::published_account(&second_source, "alpha", 3.0);
        b.theoretical_fee_rate = Some(0.0003);
        archive
            .append(100, &strategy, Vec::new(), vec![a.clone(), b.clone()])
            .unwrap();
        // A repeated target still archives a message but cannot add an execution.
        archive
            .append(100, &strategy, Vec::new(), vec![a.clone(), b.clone()])
            .unwrap();
        strategy.targets.get_mut("BTCUSDT").unwrap().qty = 3.0;
        archive
            .append(101, &strategy, Vec::new(), vec![a, b])
            .unwrap();
        let fees = BTreeMap::from([(first_source.clone(), 0.0004.into())]);
        let scope_a = vec![first_source.clone()];
        let scope_b = vec![second_source.clone()];
        let (a, b) = tokio::join!(
            cache.query(fees.clone(), 101, &scope_a, Some("alpha")),
            cache.query(BTreeMap::new(), 101, &scope_b, None)
        );
        let a = a.unwrap().unwrap();
        let b = b.unwrap().unwrap();
        assert_eq!(
            a.iter().map(|delta| delta.delta_qty).collect::<Vec<_>>(),
            [2.0, 4.0]
        );
        assert!(a.iter().all(|delta| delta.legacy_fee
            && delta.fee_rate == 0.0004
            && delta.target_signal == -1));
        assert_eq!(
            b.iter().map(|delta| delta.delta_qty).collect::<Vec<_>>(),
            [3.0, 6.0]
        );
        assert!(
            b.iter()
                .all(|delta| !delta.legacy_fee && delta.fee_rate == 0.0003)
        );
        assert_eq!(cache.status().processed_messages, 3);
        let status = cache.status();
        assert_eq!(status.retained_deltas, Some(4));
        assert!(
            status.delta_buffer_bytes.unwrap()
                >= status.retained_deltas.unwrap() * std::mem::size_of::<IndexedDelta>()
        );
        {
            let _busy = cache.state.lock().unwrap();
            assert_eq!(cache.status().retained_deltas, None);
        }
        let mut stopped = crate::position_archive::published_account(&first_source, "alpha", 0.0);
        stopped.theoretical_fee_rate = Some(-0.0001);
        archive
            .append(101, &strategy, Vec::new(), vec![stopped])
            .unwrap();
        let changed_fees = BTreeMap::from([(first_source.clone(), 0.0008.into())]);
        let resumed = cache
            .query(changed_fees.clone(), 101, &scope_a, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resumed.len(), 3);
        assert_eq!(resumed[0].fee_rate, 0.0008);
        assert_eq!(resumed[2].delta_qty, -6.0);
        assert_eq!(resumed[2].seq, 1);
        assert_eq!(resumed[2].fee_rate, -0.0001);
        assert_eq!(cache.status().processed_messages, 4);
        assert_eq!(
            cache
                .query(fees, 100, &scope_a, None)
                .await
                .unwrap()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(cache.status().processed_messages, 4);
        let restarted = TheoreticalTargetCache::new(config, archive);
        assert_eq!(
            restarted
                .query(changed_fees, 101, &scope_a, None)
                .await
                .unwrap()
                .unwrap(),
            resumed
        );
        assert!(
            cache
                .query(BTreeMap::new(), 101, &scope_a, None)
                .await
                .is_err()
        );
        // An old HTTP request can finish after newer requests. It must not
        // overwrite the existing same-time row or disappear behind the cursor.
        let mut late_strategy = strategy.clone();
        late_strategy.targets.get_mut("BTCUSDT").unwrap().qty = 2.0;
        let late = cache
            .archive
            .append(
                100,
                &late_strategy,
                Vec::new(),
                vec![crate::position_archive::published_account(
                    &first_source,
                    "alpha",
                    2.0,
                )],
            )
            .unwrap();
        assert_eq!(late.seq, 2);
        let repaired = cache
            .query(
                BTreeMap::from([(first_source, 0.0008.into())]),
                101,
                &scope_a,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            repaired
                .iter()
                .map(|delta| delta.delta_qty)
                .collect::<Vec<_>>(),
            [2.0, 2.0, 2.0, -6.0]
        );
        assert_eq!(cache.archive.latest_cursor(), (101, 1));
    }

    #[tokio::test]
    async fn recent_late_target_rebuilds_the_tail_without_losing_its_next_delta() {
        let dir = tempfile::TempDir::new().unwrap();
        let archive = Arc::new(
            PositionArchive::open(crate::manager_db::ManagerDb::open(dir.path()).unwrap()).unwrap(),
        );
        let config: AppConfig =
            toml::from_str(include_str!("../config/cta-manager.example.toml")).unwrap();
        let source = config.sources[0].id.clone();
        let cache = TheoreticalTargetCache::new(Arc::new(config), archive.clone());
        let mut strategy = crate::strategy_catalog::PositionStrategy {
            strategy_name: "alpha".into(),
            targets: BTreeMap::from([(
                "BTCUSDT".into(),
                crate::order_config::TargetPosition {
                    clear: false,
                    qty: 1.0,
                    signal: 0,
                },
            )]),
            symbol_order_strategy_overrides: BTreeMap::new(),
            paced_twap_minutes: None,
            updated_at_us: 1,
        };
        let end = now_us();
        let fees = BTreeMap::from([(source.clone(), 0.0004.into())]);
        let accounts = vec![crate::position_archive::published_account(
            &source, "alpha", 2.0,
        )];
        archive
            .append(end - 20_000_000, &strategy, Vec::new(), accounts.clone())
            .unwrap();
        let first = cache
            .query(fees.clone(), end, &[], None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].delta_qty, 2.0);
        strategy.targets.get_mut("BTCUSDT").unwrap().qty = 2.0;
        archive
            .append(end - 30_000_000, &strategy, Vec::new(), accounts)
            .unwrap();
        let repaired = cache
            .query(fees.clone(), end, &[], None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            repaired
                .iter()
                .map(|delta| delta.delta_qty)
                .collect::<Vec<_>>(),
            [4.0, -2.0]
        );
        assert_eq!(cache.state.lock().unwrap().cursor, None);
        assert_eq!(
            cache.query(fees, end, &[], None).await.unwrap().unwrap(),
            repaired
        );
    }

    fn cached_market() -> (tempfile::TempDir, KlineStore, i64, Vec<crate::kline::Kline>) {
        let dir = tempfile::TempDir::new().unwrap();
        let store = KlineStore::from_db(
            crate::manager_db::ManagerDb::open(dir.path()).unwrap(),
            Default::default(),
        )
        .unwrap();
        let start = now_us().div_euclid(MINUTE_US) * MINUTE_US - crate::kline::DAY_US;
        let volumes = [1.0, 100.0, 1.0, 1000.0, 1.0];
        let bars = (0..6)
            .map(|index| {
                let volume = if index == 0 { 1.0 } else { volumes[index - 1] };
                let price = if index == 0 {
                    100.0
                } else {
                    99.0 + index as f64
                };
                crate::kline::Kline {
                    open_ts_us: start + (index as i64 - 1) * MINUTE_US,
                    open: 100.0,
                    high: 110.0,
                    low: 90.0,
                    close: if index == 0 { 100.0 } else { 105.0 },
                    base_volume: volume,
                    quote_volume: volume * price,
                    trades: 10,
                }
            })
            .collect::<Vec<_>>();
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        (dir, store, start, bars)
    }

    #[test]
    fn cross_spread_theory_prices_and_marks_both_exchanges_independently() {
        let (_dir, store, start, mut bars) = cached_market();
        for bar in &mut bars {
            bar.open *= 2.0;
            bar.high *= 2.0;
            bar.low *= 2.0;
            bar.close *= 2.0;
            bar.quote_volume *= 2.0;
        }
        store
            .save_page(
                "okex-futures:BTCUSDT",
                start - MINUTE_US,
                start + 5 * MINUTE_US,
                &bars,
            )
            .unwrap();
        let bn = delta(start);
        let mut okx = bn.clone();
        okx.venue = "okex-futures".into();
        assert_eq!(
            okx.prices(&store).unwrap().unwrap().average(),
            bn.prices(&store)
                .unwrap()
                .unwrap()
                .average()
                .map(|p| 2.0 * p)
        );
        let carry = BTreeMap::from([
            (
                (
                    "bn".into(),
                    "BTCUSDT".into(),
                    "binance-futures".into(),
                    None,
                ),
                2.0,
            ),
            (
                ("okx".into(), "BTCUSDT".into(), "okex-futures".into(), None),
                -2.0,
            ),
        ]);
        let mut output = TheoreticalNavTimeline::default();
        rebuild_timeline(
            &[],
            carry,
            Vec::new(),
            &store,
            start,
            start + 5 * MINUTE_US,
            100,
            &mut output,
        )
        .unwrap();
        assert!(output.unavailable_reason.is_none());
        assert_eq!(output.points[0].nav_change_before_fee_quote, 0.0);
        assert!((output.points.last().unwrap().nav_change_before_fee_quote + 10.0).abs() < 1e-10);
    }

    #[tokio::test]
    async fn browser_theory_returns_pending_during_initial_history_rebuild() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = crate::manager_db::ManagerDb::open(dir.path()).unwrap();
        let trading_config = dir.path().join("trade_engine.toml");
        std::fs::write(&trading_config, "local_ips = [\"198.51.100.9\"]").unwrap();
        let store = KlineStore::from_db(
            db.clone(),
            crate::config::KlineConfig {
                enabled: true,
                local_ip: Some("10.1.1.2".parse().unwrap()),
                public_ip: Some("198.51.100.4".parse().unwrap()),
                trade_engine_configs: vec![trading_config],
                ..Default::default()
            },
        )
        .unwrap();
        let start = now_us() - 60 * MINUTE_US;
        let archive = Arc::new(PositionArchive::open(db).unwrap());
        let config: AppConfig =
            toml::from_str(include_str!("../config/cta-manager.example.toml")).unwrap();
        let source_ids = vec![config.sources[0].id.clone()];
        let models = resolve_models(&config, &source_ids).unwrap();
        let targets = TheoreticalTargetCache::new(Arc::new(config), archive);
        targets.loading.store(true, Ordering::Release);
        let curve = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            load_timeline_with_models(
                BTreeMap::new(),
                &targets,
                &store,
                start,
                start + 5 * MINUTE_US,
                &source_ids,
                100,
                models,
                now_us(),
                TimelineWait::Browser,
            ),
        )
        .await
        .expect("browser theory must not wait for the initial target history")
        .unwrap();
        assert!(curve.loading);
        assert!(curve.points.is_empty());
        assert_eq!(
            curve.unavailable_reason.as_deref(),
            Some("目标历史正在后台读取，完成后自动更新曲线")
        );
    }

    #[tokio::test]
    async fn completed_curve_cache_skips_reads_and_invalidates_on_fees_targets_and_candles() {
        let (_fixture, _fixture_store, start, mut bars) = cached_market();
        let mut extra = *bars.last().unwrap();
        extra.open_ts_us += MINUTE_US;
        bars.push(extra);
        let dir = tempfile::TempDir::new().unwrap();
        let db = crate::manager_db::ManagerDb::open(dir.path()).unwrap();
        let trading_config = dir.path().join("trade_engine.toml");
        std::fs::write(&trading_config, "local_ips = [\"198.51.100.9\"]").unwrap();
        let store = KlineStore::from_db(
            db.clone(),
            crate::config::KlineConfig {
                enabled: true,
                local_ip: Some("10.1.1.2".parse().unwrap()),
                public_ip: Some("198.51.100.4".parse().unwrap()),
                trade_engine_configs: vec![trading_config],
                ..Default::default()
            },
        )
        .unwrap();
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 6 * MINUTE_US, &bars)
            .unwrap();
        let archive = Arc::new(PositionArchive::open(db).unwrap());
        let config: AppConfig =
            toml::from_str(include_str!("../config/cta-manager.example.toml")).unwrap();
        let source = config.sources[0].id.clone();
        let targets = TheoreticalTargetCache::new(Arc::new(config), archive.clone());
        let end = start;
        let idle = vec!["idle-source".to_owned()];
        let models = ExecutionModels::from([(idle[0].clone(), ExecutionModel::InstantTaker)]);
        let recent_start = end - 7 * crate::kline::DAY_US;
        let historical_start = first_complete_open(store.cutoff_us(now_us())) + 2 * MINUTE_US;
        for (from, cacheable) in [(recent_start, true), (historical_start, false)] {
            let curve = load_timeline_with_models(
                BTreeMap::new(),
                &targets,
                &store,
                from,
                end,
                &idle,
                200,
                models.clone(),
                now_us(),
                TimelineWait::Initial,
            )
            .await
            .unwrap();
            assert!(!curve.points.is_empty());
            let key = CurveQueryKey {
                execution_models: models.clone().into(),
                closed_through: None,
                start: from,
                end,
                max_points: 200,
                sources: idle.clone(),
                fees: vec![],
                candle_revision: 0,
                target_revision: targets.state.lock().unwrap().query_revision(&idle, end),
            };
            assert_eq!(targets.curves.get(&key).is_some(), cacheable);
        }
        let mut strategy = crate::strategy_catalog::PositionStrategy {
            strategy_name: "alpha".into(),
            targets: BTreeMap::from([(
                "BTCUSDT".into(),
                crate::order_config::TargetPosition {
                    clear: false,
                    qty: 5.0,
                    signal: 0,
                },
            )]),
            symbol_order_strategy_overrides: BTreeMap::new(),
            paced_twap_minutes: None,
            updated_at_us: start,
        };
        let accounts = vec![crate::position_archive::published_account(
            &source, "alpha", 1.0,
        )];
        archive
            .append(start, &strategy, Vec::new(), accounts.clone())
            .unwrap();
        let sources = [source.clone()];
        let rates = BTreeMap::from([(source.clone(), 0.0002.into())]);
        let first = load_timeline(
            rates.clone(),
            &targets,
            &store,
            start,
            start + 5 * MINUTE_US,
            &sources,
            100,
            crate::theoretical_execution::ExecutionModel::Vwap3m,
        )
        .await
        .unwrap();
        assert!(!first.points.is_empty());
        let reads = store.status();
        let repeated = load_timeline(
            rates.clone(),
            &targets,
            &store,
            start,
            start + 5 * MINUTE_US,
            &sources,
            100,
            crate::theoretical_execution::ExecutionModel::Vwap3m,
        )
        .await
        .unwrap();
        assert_eq!(first.points, repeated.points);
        assert_eq!(store.status().cache_hits, reads.cache_hits);
        assert_eq!(store.status().pricing_cache_hits, reads.pricing_cache_hits);
        // A real later target and unrelated candle downloads do not change
        // this fixed historical window or force it through pricing again.
        let mut later = strategy.clone();
        later.targets.get_mut("BTCUSDT").unwrap().qty = 13.0;
        archive
            .append(start + 20 * MINUTE_US, &later, Vec::new(), accounts.clone())
            .unwrap();
        let mut outside = bars[0];
        outside.open_ts_us = start + 20 * MINUTE_US;
        store
            .save_page(
                "BTCUSDT",
                outside.open_ts_us,
                outside.end_ts_us(),
                &[outside],
            )
            .unwrap();
        store
            .save_page("ETHUSDT", start - MINUTE_US, start + 6 * MINUTE_US, &bars)
            .unwrap();
        archive
            .append(
                start + 21 * MINUTE_US,
                &strategy,
                Vec::new(),
                vec![crate::position_archive::published_account(
                    "unselected",
                    "alpha",
                    1.0,
                )],
            )
            .unwrap();
        let guard = crate::nav::daily::replay_lock_async().await;
        let cached = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            load_timeline(
                rates.clone(),
                &targets,
                &store,
                start,
                start + 5 * MINUTE_US,
                &sources,
                100,
                ExecutionModel::Vwap3m,
            ),
        )
        .await
        .expect("a later target must not send an unchanged curve through the replay queue")
        .unwrap();
        drop(guard);
        assert_eq!(cached.points, first.points);
        assert_eq!(store.status().cache_hits, reads.cache_hits);
        assert_eq!(store.status().pricing_cache_hits, reads.pricing_cache_hits);
        let higher_fee = load_timeline(
            BTreeMap::from([(source, 0.0004.into())]),
            &targets,
            &store,
            start,
            start + 5 * MINUTE_US,
            &sources,
            100,
            crate::theoretical_execution::ExecutionModel::Vwap3m,
        )
        .await
        .unwrap();
        assert_eq!(
            higher_fee
                .points
                .last()
                .unwrap()
                .estimated_trading_fee_quote,
            first.points.last().unwrap().estimated_trading_fee_quote * 2.0
        );
        strategy.targets.get_mut("BTCUSDT").unwrap().qty = 7.0;
        archive
            .append(start + 1, &strategy, Vec::new(), accounts)
            .unwrap();
        let late = load_timeline(
            rates.clone(),
            &targets,
            &store,
            start,
            start + 5 * MINUTE_US,
            &sources,
            100,
            crate::theoretical_execution::ExecutionModel::Vwap3m,
        )
        .await
        .unwrap();
        assert!(!late.points.is_empty());
        assert_ne!(late.points, first.points);
        bars[2].quote_volume *= 1.01;
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 6 * MINUTE_US, &bars)
            .unwrap();
        let corrected = load_timeline(
            rates,
            &targets,
            &store,
            start,
            start + 5 * MINUTE_US,
            &sources,
            100,
            crate::theoretical_execution::ExecutionModel::Vwap3m,
        )
        .await
        .unwrap();
        assert!(!corrected.points.is_empty());
        assert_ne!(corrected.points, late.points);
        let partial_fees = BTreeMap::from([(sources[0].clone(), 0.0002.into())]);
        let partial = load_timeline(
            partial_fees.clone(),
            &targets,
            &store,
            start + 2 * MINUTE_US,
            start + 5 * MINUTE_US,
            &sources,
            100,
            ExecutionModel::Vwap3m,
        )
        .await
        .unwrap();
        bars[1].base_volume = 0.0;
        bars[1].quote_volume = 0.0;
        bars[1].trades = 0;
        store
            .save_page("BTCUSDT", start, start + MINUTE_US, &[bars[1]])
            .unwrap();
        let repaired_baseline = load_timeline(
            partial_fees,
            &targets,
            &store,
            start + 2 * MINUTE_US,
            start + 5 * MINUTE_US,
            &sources,
            100,
            ExecutionModel::Vwap3m,
        )
        .await
        .unwrap();
        assert!(!repaired_baseline.points.is_empty());
        assert_ne!(partial.points, repaired_baseline.points);
        assert_eq!(store.status().requests, 0);
    }
    fn delta(start: i64) -> VirtualDelta {
        VirtualDelta {
            execution_model: ExecutionModel::Twap5m,
            source_id: "test".into(),
            binding_name: "a".into(),
            strategy_name: "a".into(),
            symbol: "BTCUSDT".into(),
            venue: "binance-futures".into(),
            received_at_us: start,
            seq: 0,
            delta_qty: 5.0,
            fee_rate: 0.0002,
            archived_taker_fee_rate: None,
            legacy_fee: false,
            target_signal: 0,
        }
    }
    #[test]
    fn instant_taker_uses_arrival_minute_open_without_backdating_inventory() {
        let (_dir, store, start, mut bars) = cached_market();
        bars[1].open = 99.25;
        bars[1].base_volume = 0.0;
        bars[1].quote_volume = 0.0;
        bars[1].trades = 0;
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        for offset in [0, 3_000_000, MINUTE_US - 1] {
            for quantity in [5.0, -5.0] {
                let mut d = delta(start + offset);
                d.execution_model = ExecutionModel::InstantTaker;
                d.delta_qty = quantity;
                d.fee_rate = 0.0007;
                assert_eq!(d.open_ts_us(0), start);
                assert_eq!(d.execution_ts_us(), start + offset);
                assert_eq!(d.slice_ts_us(0), start + offset);
                assert_eq!(d.pricing_end_ts_us(), start + MINUTE_US);
                let price = d.prices(&store).unwrap().unwrap();
                assert_eq!(price.prices, vec![Some(99.25)]);
                assert_eq!(price.quantity(quantity, 0), quantity);
                assert_eq!(price.quantity_weights, vec![1.0]);
                assert_eq!(price.zero_volume_fallback_sample_count, 0);
                let mut output = TheoreticalNavTimeline::default();
                rebuild_timeline(
                    &[d.clone()],
                    BTreeMap::new(),
                    vec![(d.slice_ts_us(0), 0, 0)],
                    &store,
                    start,
                    start + 2 * MINUTE_US,
                    100,
                    &mut output,
                )
                .unwrap();
                assert_eq!(output.points[0].nav_change_before_fee_quote, 0.0);
                let last = output.points.last().unwrap();
                assert!(
                    (last.nav_change_before_fee_quote - quantity * (105.0 - 99.25)).abs() < 1e-10
                );
                assert!(
                    (last.estimated_trading_fee_quote - quantity.abs() * 99.25 * 0.0007).abs()
                        < 1e-10
                );
            }
        }
        let mut d = delta(start + 3_000_000);
        d.execution_model = ExecutionModel::InstantTaker;
        let mut carried = TheoreticalNavTimeline::default();
        rebuild_timeline(
            &[d.clone()],
            BTreeMap::new(),
            vec![(d.slice_ts_us(0), 0, 0)],
            &store,
            start + 4_000_000,
            start + 2 * MINUTE_US,
            100,
            &mut carried,
        )
        .unwrap();
        assert_eq!(
            carried.points.last().unwrap().estimated_trading_fee_quote,
            0.0
        );
        assert_eq!(
            carried.points.last().unwrap().nav_change_before_fee_quote,
            25.0
        );
        bars[1].open = 98.5;
        store
            .save_page("BTCUSDT", start, start + MINUTE_US, &[bars[1]])
            .unwrap();
        assert_eq!(d.prices(&store).unwrap().unwrap().average(), Some(98.5));
        d.received_at_us = start + MINUTE_US;
        assert_eq!(d.open_ts_us(0), start + MINUTE_US);
        assert_eq!(
            d.prices(&store).unwrap().unwrap().average(),
            Some(bars[2].open)
        );
        d.received_at_us = start + 6 * MINUTE_US;
        assert!(d.prices(&store).unwrap().is_none());
    }

    #[test]
    fn rapidx_vwap_weights_quantity_and_fees_with_exact_window_boundaries() {
        let (_dir, store, start, mut bars) = cached_market();
        bars[3].base_volume = 1000.0;
        bars[3].quote_volume = 102_000.0;
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        let expected = (100.0 + 10100.0 + 102000.0) / 1101.0;
        let mut d = delta(start);
        d.execution_model = ExecutionModel::Vwap3m;
        let priced = d.prices(&store).unwrap().unwrap();
        assert_eq!(priced.prices, vec![Some(100.0), Some(101.0), Some(102.0)]);
        assert_eq!(priced.average(), Some(expected));
        assert!((expected - 101.0).abs() > 0.9);
        assert_eq!(d.execution_ts_us(), start + 3 * MINUTE_US);
        let mut unaligned = d.clone();
        unaligned.received_at_us += 1;
        assert_eq!(unaligned.open_ts_us(0), start + MINUTE_US);
        assert_eq!(unaligned.execution_ts_us(), start + 4 * MINUTE_US);
        assert_eq!(
            delta(start).prices(&store).unwrap().unwrap().average(),
            Some(102.0)
        );
        for sign in [1.0, -1.0] {
            d.delta_qty = sign * 5.0;
            for window_start in [start, start + MINUTE_US, start + MINUTE_US + MINUTE_US / 2] {
                let fills = (0..3)
                    .map(|slice| (start + (slice as i64 + 1) * MINUTE_US, 0, slice))
                    .collect();
                let mut output = TheoreticalNavTimeline::default();
                rebuild_timeline(
                    &[d.clone()],
                    BTreeMap::new(),
                    fills,
                    &store,
                    window_start,
                    start + 3 * MINUTE_US,
                    100,
                    &mut output,
                )
                .unwrap();
                assert_eq!(output.points[0].nav_change_before_fee_quote, 0.0);
                assert_eq!(output.points[0].estimated_trading_fee_quote, 0.0);
                let last = output.points.last().unwrap();
                let after_first = window_start > start + MINUTE_US;
                let expected_pnl = if after_first {
                    sign * 5.0 * (100.0 * (105.0 - 101.0) + 1000.0 * (105.0 - 102.0)) / 1101.0
                } else {
                    sign * 5.0 * (105.0 - expected)
                };
                let expected_fee =
                    5.0 * (expected - if after_first { 100.0 / 1101.0 } else { 0.0 }) * d.fee_rate;
                assert!((last.nav_change_before_fee_quote - expected_pnl).abs() < 1e-10);
                assert!((last.estimated_trading_fee_quote - expected_fee).abs() < 1e-10);
            }
        }
        assert_eq!(store.status().requests, 0);
    }

    #[test]
    fn rapidx_twap_averages_exactly_three_minutes_and_repairs_empty_volume() {
        let (_dir, store, start, mut bars) = cached_market();
        let mut d = delta(start);
        d.execution_model = ExecutionModel::Twap3m;
        let prices = d.prices(&store).unwrap().unwrap();
        assert_eq!(prices.average(), Some(101.0));
        assert_eq!(prices.quantity_weights, vec![1.0 / 3.0; 3]);
        for sign in [1.0, -1.0] {
            d.delta_qty = sign * 6.0;
            for window_start in [start, start + MINUTE_US, start + MINUTE_US + 1] {
                let mut curve = TheoreticalNavTimeline::default();
                rebuild_timeline(
                    &[d.clone()],
                    BTreeMap::new(),
                    (0..3)
                        .map(|i| (start + (i as i64 + 1) * MINUTE_US, 0, i))
                        .collect(),
                    &store,
                    window_start,
                    start + 3 * MINUTE_US,
                    100,
                    &mut curve,
                )
                .unwrap();
                let end = curve.points.last().unwrap();
                let partial = window_start > start + MINUTE_US;
                let expected_pnl = if partial {
                    sign * 2.0 * (4.0 + 3.0)
                } else {
                    sign * 6.0 * 4.0
                };
                let expected_fee = if partial {
                    2.0 * (101.0 + 102.0)
                } else {
                    6.0 * 101.0
                } * d.fee_rate;
                assert!((end.nav_change_before_fee_quote - expected_pnl).abs() < 1e-10);
                assert!((end.estimated_trading_fee_quote - expected_fee).abs() < 1e-10);
                assert_eq!(curve.points[0].nav_change_before_fee_quote, 0.0);
            }
        }
        let original = bars[2];
        bars[2].base_volume = 0.0;
        bars[2].quote_volume = 0.0;
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        let priced = d.prices(&store).unwrap().unwrap();
        assert_eq!(
            priced.average(),
            Some((100.0 + original.close + 102.0) / 3.0)
        );
        assert_eq!(priced.zero_volume_fallback_sample_count, 1);
        assert_eq!(priced.quantity_weights, vec![1.0 / 3.0; 3]);
        assert_eq!(priced.zero_volume_skipped_sample_count, 0);
        assert!(
            store
                .window_prices("BTCUSDT", start, ExecutionModel::Vwap3m)
                .unwrap()
                .unwrap()
                .average()
                .is_some()
        );
        bars[2] = original;
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        assert_eq!(d.prices(&store).unwrap().unwrap().average(), Some(101.0));
        assert_eq!(
            delta(start).prices(&store).unwrap().unwrap().average(),
            Some(102.0)
        );
        assert_eq!(store.status().requests, 0);
    }

    #[test]
    fn rapidx_empty_minutes_use_closes_but_missing_candles_remain_missing() {
        let (_dir, store, start, mut bars) = cached_market();
        let mut d = delta(start);
        d.execution_model = ExecutionModel::Vwap3m;
        assert!(d.prices(&store).unwrap().unwrap().average().is_some());
        assert_eq!(
            delta(start).prices(&store).unwrap().unwrap().average(),
            Some(102.0)
        );
        bars[2].base_volume = 0.0;
        bars[2].quote_volume = 0.0;
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        let sparse = d.prices(&store).unwrap().unwrap();
        assert_eq!(sparse.quantity_weights, vec![0.5, 0.0, 0.5]);
        assert_eq!(sparse.prices, vec![Some(100.0), None, Some(102.0)]);
        assert_eq!(sparse.average(), Some(101.0));
        assert_eq!(sparse.quantity(5.0, 1), 0.0);
        for bar in &mut bars[1..4] {
            bar.base_volume = 0.0;
            bar.quote_volume = 0.0;
        }
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        let empty = d.prices(&store).unwrap().unwrap();
        let close_mean = bars[1..4].iter().map(|bar| bar.close).sum::<f64>() / 3.0;
        assert_eq!(empty.average(), Some(close_mean));
        assert_eq!(empty.zero_volume_fallback_sample_count, 3);
        assert_eq!(empty.quantity_weights, vec![1.0 / 3.0; 3]);
        assert_eq!(empty.zero_volume_skipped_sample_count, 0);
        assert_eq!(
            delta(start).prices(&store).unwrap().unwrap().average(),
            Some(103.5)
        );
        let fills = (0..3)
            .map(|slice| (start + (slice as i64 + 1) * MINUTE_US, 0, slice))
            .collect();
        let mut output = TheoreticalNavTimeline::default();
        rebuild_timeline(
            &[d.clone()],
            BTreeMap::new(),
            fills,
            &store,
            start,
            start + 3 * MINUTE_US,
            100,
            &mut output,
        )
        .unwrap();
        assert!(!output.points.is_empty());
        assert!(!output.loading);
        assert!(output.unavailable_reason.is_none());
        assert_eq!(output.zero_volume_fallback_sample_count, 3);
        let last = output.points.last().unwrap();
        assert!(
            (last.nav_change_before_fee_quote - d.delta_qty * (bars[3].close - close_mean)).abs()
                < 1e-10
        );
        assert!(
            (last.estimated_trading_fee_quote - d.delta_qty.abs() * close_mean * d.fee_rate).abs()
                < 1e-10
        );
        bars[2].base_volume = 2.0;
        bars[2].quote_volume = 204.0;
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        assert_eq!(d.prices(&store).unwrap().unwrap().average(), Some(102.0));
        let missing_dir = tempfile::tempdir().unwrap();
        let missing_store = KlineStore::from_db(
            crate::manager_db::ManagerDb::open(missing_dir.path()).unwrap(),
            Default::default(),
        )
        .unwrap();
        missing_store
            .save_page("BTCUSDT", start, start + 3 * MINUTE_US, &[bars[1], bars[3]])
            .unwrap();
        assert!(d.prices(&missing_store).unwrap().is_none());
        missing_store
            .save_page(
                "BTCUSDT",
                start + MINUTE_US,
                start + 2 * MINUTE_US,
                &[bars[2]],
            )
            .unwrap();
        assert_eq!(
            d.prices(&missing_store).unwrap().unwrap().average(),
            Some(102.0)
        );
        // Only three candles are required for RapidX; native still needs five.
        assert!(delta(start).prices(&missing_store).unwrap().is_none());
    }

    #[tokio::test]
    async fn rapidx_nav_and_cost_share_pricing_and_scoped_cache_models() {
        let (_fixture, _, start, mut bars) = cached_market();
        bars[3].base_volume = 1000.0;
        bars[3].quote_volume = 102000.0;
        let dir = tempfile::tempdir().unwrap();
        let db = crate::manager_db::ManagerDb::open(&dir.path().join("db")).unwrap();
        let trading = dir.path().join("trade.toml");
        std::fs::write(&trading, "local_ips = [\"198.51.100.9\"]").unwrap();
        let store = KlineStore::from_db(
            db.clone(),
            crate::config::KlineConfig {
                enabled: true,
                local_ip: Some("10.1.1.2".parse().unwrap()),
                public_ip: Some("198.51.100.4".parse().unwrap()),
                trade_engine_configs: vec![trading],
                ..Default::default()
            },
        )
        .unwrap();
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        let mut config: AppConfig =
            toml::from_str(include_str!("../config/cta-manager.example.toml")).unwrap();
        config.sources.truncate(1);
        let mut rapidx = config.sources[0].clone();
        config.sources[0].id = "native".into();
        config.sources[0].env_path = Some(dir.path().join("native.env"));
        rapidx.id = "rapidx".into();
        let rapidx_env = dir.path().join("rapidx.env");
        rapidx.env_path = Some(rapidx_env.clone());
        std::fs::write(
            config.sources[0].env_path.as_ref().unwrap(),
            "TRADE_ENGINE_EXEC_BACKEND='native'",
        )
        .unwrap();
        std::fs::write(&rapidx_env, "TRADE_ENGINE_EXEC_BACKEND='rapidx'").unwrap();
        config.sources.push(rapidx);
        let archive = Arc::new(PositionArchive::open(db).unwrap());
        let strategy = crate::strategy_catalog::PositionStrategy {
            strategy_name: "alpha".into(),
            targets: BTreeMap::from([(
                "BTCUSDT".into(),
                crate::order_config::TargetPosition {
                    clear: false,
                    qty: 5.0,
                    signal: 0,
                },
            )]),
            symbol_order_strategy_overrides: BTreeMap::new(),
            paced_twap_minutes: None,
            updated_at_us: start,
        };
        archive
            .append(
                start,
                &strategy,
                Vec::new(),
                vec![
                    crate::position_archive::published_account("native", "alpha", 1.0),
                    crate::position_archive::published_account("rapidx", "alpha", 1.0),
                ],
            )
            .unwrap();
        let targets = TheoreticalTargetCache::new(Arc::new(config.clone()), archive);
        let mut fees: BTreeMap<String, TheoreticalFeeRates> = BTreeMap::from([
            ("native".into(), 0.0002.into()),
            ("rapidx".into(), 0.0002.into()),
        ]);
        fees.get_mut("rapidx").unwrap().taker_default = 0.0007;
        let end = start + 5 * MINUTE_US;
        let mut curves = Vec::new();
        for (source, model, expected) in [
            ("native", ExecutionModel::Twap5m, 102.0),
            ("rapidx", ExecutionModel::Vwap3m, 112200.0 / 1101.0),
            ("rapidx", ExecutionModel::Twap3m, 101.0),
            ("rapidx", ExecutionModel::InstantTaker, bars[1].open),
        ] {
            let scope = vec![source.to_string()];
            let curve = load_timeline(
                fees.clone(),
                &targets,
                &store,
                start,
                end,
                &scope,
                100,
                model,
            )
            .await
            .unwrap();
            let cost = crate::acquisition_cost::report_acquisition_cost(
                fees.clone(),
                &config,
                &targets,
                &store,
                &BTreeMap::new(),
                start,
                end,
                end,
                &scope,
                None,
                1,
                100,
                None,
                None,
                Default::default(),
                model,
            )
            .await
            .unwrap();
            assert_eq!(curve.execution_model, Some(model));
            assert_eq!(cost.execution_model, Some(model));
            assert_eq!(cost.rows.len(), 1);
            let row = &cost.rows[0];
            assert_eq!(row.execution_model, model);
            assert_eq!(row.sample_prices.len(), model.sample_count());
            assert_eq!(row.sample_quantity_weights.len(), model.sample_count());
            assert_eq!(
                row.virtual_execution_ts_us,
                start + model.window_secs() as i64 * 1_000_000
            );
            assert_eq!(row.virtual_vwap, expected);
            if model == ExecutionModel::InstantTaker {
                assert!((row.virtual_fee_usdt - 5.0 * expected * 0.0007).abs() < 1e-12);
            }
            let last = curve.points.last().unwrap();
            assert!((last.nav_change_before_fee_quote - 5.0 * (105.0 - expected)).abs() < 1e-10);
            assert!((last.estimated_trading_fee_quote - row.virtual_fee_usdt).abs() < 1e-10);
            let reads = store.status().disk_batch_reads;
            assert_eq!(
                load_timeline(
                    fees.clone(),
                    &targets,
                    &store,
                    start,
                    end,
                    &scope,
                    100,
                    model
                )
                .await
                .unwrap(),
                curve
            );
            assert_eq!(reads, store.status().disk_batch_reads);
            curves.push(curve);
        }
        let mixed = load_timeline(
            fees.clone(),
            &targets,
            &store,
            start,
            end,
            &[],
            100,
            crate::theoretical_execution::ExecutionModel::Vwap3m,
        )
        .await
        .unwrap();
        assert_eq!(mixed.execution_model, None);
        let expected_sum: f64 = curves[..2]
            .iter()
            .map(|c| c.points.last().unwrap().nav_change_after_fee_quote)
            .sum();
        assert!(
            (mixed.points.last().unwrap().nav_change_after_fee_quote - expected_sum).abs() < 1e-10
        );
        let mixed_twap = load_timeline(
            fees.clone(),
            &targets,
            &store,
            start,
            end,
            &[],
            100,
            crate::theoretical_execution::ExecutionModel::Twap3m,
        )
        .await
        .unwrap();
        assert_eq!(mixed_twap.execution_model, None);
        let expected = curves[0].points.last().unwrap().nav_change_after_fee_quote
            + curves[2].points.last().unwrap().nav_change_after_fee_quote;
        assert!(
            (mixed_twap.points.last().unwrap().nav_change_after_fee_quote - expected).abs() < 1e-10
        );
        assert_eq!(
            crate::theoretical_execution::references(&config, &["native".into()]).unwrap(),
            vec![ExecutionModel::Twap5m]
        );
        assert_eq!(
            crate::theoretical_execution::references(&config, &["rapidx".into()]).unwrap(),
            vec![
                ExecutionModel::Vwap3m,
                ExecutionModel::Twap3m,
                ExecutionModel::InstantTaker
            ]
        );
        // Zero-volume windows use the same close prices, quantities and fees in
        // both report paths. Restoring a candle must invalidate both caches.
        let original_bars = bars.clone();
        for bar in &mut bars[1..4] {
            bar.base_volume = 0.0;
            bar.quote_volume = 0.0;
        }
        store
            .save_page("BTCUSDT", start - MINUTE_US, end, &bars)
            .unwrap();
        let mean_close = bars[1..4].iter().map(|bar| bar.close).sum::<f64>() / 3.0;
        for twap in [ExecutionModel::Vwap3m, ExecutionModel::Twap3m] {
            let scope = vec!["rapidx".to_owned()];
            let curve = load_timeline(
                fees.clone(),
                &targets,
                &store,
                start,
                end,
                &scope,
                100,
                twap,
            )
            .await
            .unwrap();
            let cost = crate::acquisition_cost::report_acquisition_cost(
                fees.clone(),
                &config,
                &targets,
                &store,
                &BTreeMap::new(),
                start,
                end,
                end,
                &scope,
                None,
                1,
                100,
                None,
                None,
                Default::default(),
                twap,
            )
            .await
            .unwrap();
            let row = &cost.rows[0];
            assert_eq!(row.virtual_vwap, mean_close);
            assert_eq!(row.zero_volume_fallback_sample_count, 3);
            assert_eq!(cost.totals.missing_virtual_delta_count, 0);
            assert_eq!(curve.zero_volume_fallback_sample_count, 3);
            assert!(curve.unavailable_reason.is_none());
            let last = curve.points.last().unwrap();
            assert!((last.nav_change_before_fee_quote - 5.0 * (105.0 - mean_close)).abs() < 1e-10);
            assert!((last.estimated_trading_fee_quote - row.virtual_fee_usdt).abs() < 1e-10);
            assert_eq!(row.reference_prices.len(), 3);
            assert!(
                row.reference_prices
                    .iter()
                    .filter(|reference| reference.execution_model != ExecutionModel::InstantTaker)
                    .all(|reference| reference.price == Some(mean_close))
            );
        }
        store
            .save_page("BTCUSDT", start - MINUTE_US, end, &original_bars)
            .unwrap();
        // Exercise current-clock tail limits, rather than only old cached ranges.
        let current_end = now_us().div_euclid(MINUTE_US) * MINUTE_US;
        let recent = (0..11)
            .map(|index| crate::kline::Kline {
                open_ts_us: current_end - (11 - index) * MINUTE_US,
                ..bars[3]
            })
            .collect::<Vec<_>>();
        store
            .save_page(
                "BTCUSDT",
                current_end - 11 * MINUTE_US,
                current_end,
                &recent,
            )
            .unwrap();
        for (source, delay, twap) in [
            ("native", 4, ExecutionModel::Twap5m),
            ("rapidx", 2, ExecutionModel::Vwap3m),
            ("rapidx", 2, ExecutionModel::Twap3m),
            ("rapidx", 0, ExecutionModel::InstantTaker),
        ] {
            let before_clock = now_us().div_euclid(MINUTE_US) * MINUTE_US;
            let latest = load_timeline(
                fees.clone(),
                &targets,
                &store,
                current_end - 5 * MINUTE_US,
                current_end,
                &[source.into()],
                100,
                twap,
            )
            .await
            .unwrap();
            let after_clock = now_us().div_euclid(MINUTE_US) * MINUTE_US;
            assert!(!latest.points.is_empty());
            assert!(
                latest.latest_point_ts_us.unwrap()
                    >= (before_clock - delay * MINUTE_US).min(current_end)
            );
            assert!(
                latest.latest_point_ts_us.unwrap()
                    <= (after_clock - delay * MINUTE_US).min(current_end)
            );
        }
        // Backend metadata is part of curve-cache identity and prefix timing.
        let scope = vec!["rapidx".to_string()];
        let TargetQueryInputs { carry, .. } = targets
            .query_inputs(
                fees.clone(),
                end,
                &scope,
                None,
                Some(start + 3 * MINUTE_US + 1),
                None,
                resolve_models(&config, &scope).unwrap(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(carry.values().copied().sum::<f64>(), 5.0);
        std::fs::write(&rapidx_env, "TRADE_ENGINE_EXEC_BACKEND='native'").unwrap();
        let changed = load_timeline(
            fees,
            &targets,
            &store,
            start,
            end,
            &scope,
            100,
            crate::theoretical_execution::ExecutionModel::Vwap3m,
        )
        .await
        .unwrap();
        assert_eq!(changed.execution_model, Some(ExecutionModel::Twap5m));
        assert_eq!(changed.points, curves[0].points);
        assert_eq!(store.status().requests, 0);
    }

    #[test]
    fn provisional_strategy_sizes_only_elapsed_quantity_and_reprices_zero_volume() {
        let (_dir, store, start, mut bars) = cached_market();
        let mut d = delta(start);
        d.execution_model = ExecutionModel::StrategyTwap(5);
        d.delta_qty = -10.;
        bars[2].base_volume = 0.;
        bars[2].quote_volume = 0.;
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        let full = d.shared_prices(&store).unwrap().unwrap();
        let partial = d
            .schedule(&store, start + 3 * MINUTE_US, false)
            .unwrap()
            .unwrap();
        assert_eq!(partial.minutes(), 3);
        assert_eq!(partial.skipped, 1);
        assert_eq!(partial.quantity(d.scheduled_quantity(&partial), 0), -3.);
        assert_eq!(partial.quantity(d.scheduled_quantity(&partial), 1), 0.);
        assert_eq!(full.quantity(d.scheduled_quantity(&full), 0), -2.5);
        assert!(d.schedule(&store, start, false).unwrap().is_none());

        // An interior hole cannot be treated as a no-trade minute.
        d.symbol = "ETHUSDT".into();
        bars.remove(3);
        store
            .save_page("ETHUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        let gap = d
            .schedule(&store, start + 5 * MINUTE_US, true)
            .unwrap()
            .unwrap();
        assert_eq!(gap.minutes(), 2);
        assert_eq!(d.scheduled_quantity(&gap), -4.);
        assert!(d.shared_prices(&store).unwrap().is_none());
    }

    #[test]
    fn pending_strategy_curve_stops_before_first_affected_slice_or_mark() {
        let (_dir, store, start, _) = cached_market();
        let mut first = delta(start);
        first.execution_model = ExecutionModel::StrategyTwap(5);
        let mut next = first.clone();
        next.received_at_us += 3 * MINUTE_US;
        let run = |deltas: &[VirtualDelta], from: i64, end: i64, allow| {
            let mut curve = TheoreticalNavTimeline::default();
            replay_timeline(
                deltas,
                BTreeMap::new(),
                None,
                &store,
                from,
                end,
                100,
                i64::MAX,
                allow,
                None,
                &mut curve,
            )
            .unwrap();
            curve
        };
        let prefix = run(
            &[first.clone(), next.clone()],
            start,
            start + 8 * MINUTE_US,
            true,
        );
        let mut shortened = next.clone();
        shortened.delta_qty = 2.;
        shortened.execution_model = ExecutionModel::StrategyTwap(2);
        let expected = run(
            &[first.clone(), shortened],
            start,
            start + 5 * MINUTE_US,
            false,
        );
        assert!(prefix.loading);
        assert_eq!(prefix.provisional_window_count, 1);
        assert_eq!(prefix.latest_point_ts_us, Some(start + 5 * MINUTE_US));
        assert_eq!(prefix.points, expected.points);
        assert_eq!(prefix.strategies[0].points, expected.strategies[0].points);
        assert_eq!(prefix.strategies[0].twap_minutes, BTreeSet::from([5]));
        assert_eq!(prefix.strategies.len(), 1);
        assert!(
            run(
                &[next.clone()],
                start + 5 * MINUTE_US,
                start + 8 * MINUTE_US,
                true
            )
            .points
            .is_empty()
        );
        assert!(
            run(&[first.clone(), next], start, start + 8 * MINUTE_US, false)
                .points
                .is_empty()
        );
        let mark_gap = run(&[first.clone()], start, start + 6 * MINUTE_US, true);
        let complete = run(&[first], start, start + 5 * MINUTE_US, false);
        assert!(mark_gap.loading);
        assert_eq!(mark_gap.points, complete.points);
        assert_eq!(mark_gap.strategies, complete.strategies);
    }

    #[test]
    fn minutes_get_equal_quantity_despite_different_volume_and_later_targets_do_not_truncate() {
        let (_dir, store, start, bars) = cached_market();
        let first = delta(start);
        let samples = first.prices(&store).unwrap().unwrap().prices;
        assert_eq!(samples, [100.0, 101.0, 102.0, 103.0, 104.0].map(Some));
        assert_eq!(samples.iter().flatten().sum::<f64>() / 5.0, 102.0);
        let weighted = bars[1..].iter().map(|c| c.quote_volume).sum::<f64>()
            / bars[1..].iter().map(|c| c.base_volume).sum::<f64>();
        assert!((weighted - 102.0).abs() > 0.5);
        let mut second = first.clone();
        second.received_at_us += MINUTE_US;
        second.delta_qty = -2.0;
        assert_eq!(first.execution_ts_us(), start + 5 * MINUTE_US);
        assert_eq!(second.execution_ts_us(), start + 6 * MINUTE_US);
    }
    #[test]
    fn empty_minute_is_skipped_and_remaining_minutes_share_the_entire_quantity() {
        let (_dir, store, start, mut bars) = cached_market();
        bars[3].base_volume = 0.0;
        bars[3].quote_volume = 0.0;
        bars[3].trades = 0;
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        let delta = delta(start);
        let priced = delta.prices(&store).unwrap().unwrap();
        assert_eq!(
            priced.prices,
            [Some(100.0), Some(101.0), None, Some(103.0), Some(104.0)]
        );
        assert_eq!(priced.average(), Some(102.0));
        assert_eq!(priced.priced_sample_count(), 4);
        assert_eq!(priced.zero_volume_skipped_sample_count, 1);
        assert_eq!(priced.zero_volume_fallback_sample_count, 0);
        let fills = (0..5)
            .map(|slice| (start + (slice as i64 + 1) * MINUTE_US, 0, slice))
            .collect();
        let mut output = TheoreticalNavTimeline::default();
        rebuild_timeline(
            &[delta],
            BTreeMap::new(),
            fills,
            &store,
            start,
            start + 5 * MINUTE_US,
            100,
            &mut output,
        )
        .unwrap();
        assert_eq!(output.zero_volume_skipped_sample_count, 1);
        assert_eq!(output.zero_volume_fallback_sample_count, 0);
        assert_eq!(output.missing_price_count, 0);
        assert!((output.points[1].nav_change_before_fee_quote - 6.25).abs() < 1e-10);
        let last = output.points.last().unwrap();
        assert!((last.nav_change_before_fee_quote - 15.0).abs() < 1e-10);
        assert!((last.estimated_trading_fee_quote - 0.102).abs() < 1e-10);
    }
    #[test]
    fn complete_empty_window_uses_closes_but_a_missing_candle_does_not() {
        let (_dir, store, start, mut bars) = cached_market();
        for bar in &mut bars[1..] {
            bar.base_volume = 0.0;
            bar.quote_volume = 0.0;
            bar.trades = 0;
        }
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        let delta = delta(start);
        let priced = delta.prices(&store).unwrap().unwrap();
        assert_eq!(priced.average(), Some(105.0));
        assert_eq!(priced.first_price(), Some(105.0));
        assert_eq!(priced.priced_sample_count(), 5);
        assert_eq!(priced.zero_volume_skipped_sample_count, 0);
        assert_eq!(priced.zero_volume_fallback_sample_count, 5);
        let fills = (0..5)
            .map(|slice| (start + (slice as i64 + 1) * MINUTE_US, 0, slice))
            .collect();
        let mut output = TheoreticalNavTimeline::default();
        rebuild_timeline(
            &[delta],
            BTreeMap::new(),
            fills,
            &store,
            start,
            start + 5 * MINUTE_US,
            100,
            &mut output,
        )
        .unwrap();
        assert_eq!(output.zero_volume_skipped_sample_count, 0);
        assert_eq!(output.zero_volume_fallback_sample_count, 5);
        assert_eq!(output.missing_price_count, 0);
        let last = output.points.last().unwrap();
        assert!(last.nav_change_before_fee_quote.abs() < 1e-10);
        assert!((last.estimated_trading_fee_quote - 0.105).abs() < 1e-10);
    }
    #[test]
    fn traded_minute_weights_reconstruct_partial_window_inventory_without_seed_fees() {
        let (_dir, store, start, mut bars) = cached_market();
        bars[3].base_volume = 0.0;
        bars[3].quote_volume = 0.0;
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        let delta = delta(start);
        let fills = (0..5)
            .map(|slice| (start + (slice as i64 + 1) * MINUTE_US, 0, slice))
            .collect();
        let mut output = TheoreticalNavTimeline::default();
        rebuild_timeline(
            &[delta],
            BTreeMap::new(),
            fills,
            &store,
            start + 2 * MINUTE_US + MINUTE_US / 2,
            start + 5 * MINUTE_US,
            100,
            &mut output,
        )
        .unwrap();
        assert_eq!(output.points[0].nav_change_before_fee_quote, 0.0);
        assert_eq!(output.points[0].estimated_trading_fee_quote, 0.0);
        let last = output.points.last().unwrap();
        assert!((last.nav_change_before_fee_quote - 3.75).abs() < 1e-10);
        assert!((last.estimated_trading_fee_quote - 0.05175).abs() < 1e-10);
    }
    #[test]
    fn minute_aligned_start_is_zero_without_dropping_its_execution_or_fee() {
        let (_dir, store, start, _) = cached_market();
        let delta = delta(start);
        let fills = (0..5)
            .map(|slice| (start + (slice as i64 + 1) * MINUTE_US, 0, slice))
            .collect::<Vec<_>>();
        let window_start = start + MINUTE_US;
        for end in [window_start, start + 5 * MINUTE_US] {
            let mut output = TheoreticalNavTimeline::default();
            rebuild_timeline(
                &[delta.clone()],
                BTreeMap::new(),
                fills
                    .iter()
                    .copied()
                    .filter(|(ts, _, _)| *ts <= end)
                    .collect(),
                &store,
                window_start,
                end,
                100,
                &mut output,
            )
            .unwrap();
            assert_eq!(output.missing_price_count, 0);
            let last = output.points.last().unwrap();
            if end > window_start {
                assert_eq!(
                    output.points[0],
                    TheoreticalNavPoint {
                        ts_us: window_start,
                        ..Default::default()
                    }
                );
                assert!((last.nav_change_before_fee_quote - 15.0).abs() < 1e-10);
                assert!((last.estimated_trading_fee_quote - 0.102).abs() < 1e-10);
            } else {
                // A one-point window is also its terminal point, so retain
                // its exact-boundary fill as factual NAV does.
                assert!((last.nav_change_before_fee_quote - 5.0).abs() < 1e-10);
                assert!((last.estimated_trading_fee_quote - 0.02).abs() < 1e-10);
            }
        }
    }
    #[test]
    fn missing_minute_suppresses_nav_and_cache_repair_reconstructs_without_ghost_holdings() {
        let (_dir, store, start, bars) = cached_market();
        let delta = delta(start);
        let fills = (0..5)
            .map(|slice| (start + (slice as i64 + 1) * MINUTE_US, 0, slice))
            .collect::<Vec<_>>();
        let mut output = TheoreticalNavTimeline::default();
        rebuild_timeline(
            &[delta.clone()],
            BTreeMap::new(),
            fills.clone(),
            &store,
            start,
            start + 5 * MINUTE_US,
            100,
            &mut output,
        )
        .unwrap();
        let final_point = output.points.last().unwrap();
        assert_eq!(output.points[0].nav_change_before_fee_quote, 0.0);
        assert!((final_point.nav_change_before_fee_quote - 15.0).abs() < 1e-10);
        assert!((final_point.estimated_trading_fee_quote - 0.102).abs() < 1e-10);
        let missing_dir = tempfile::TempDir::new().unwrap();
        let store = KlineStore::from_db(
            crate::manager_db::ManagerDb::open(missing_dir.path()).unwrap(),
            Default::default(),
        )
        .unwrap();
        let missing = bars
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != 3)
            .map(|(_, bar)| bar.clone())
            .collect::<Vec<_>>();
        store
            .save_page(
                "BTCUSDT",
                start - MINUTE_US,
                start + 5 * MINUTE_US,
                &missing,
            )
            .unwrap();
        assert!(delta.prices(&store).unwrap().is_none());
        let mut unavailable = TheoreticalNavTimeline::default();
        rebuild_timeline(
            &[delta.clone()],
            BTreeMap::new(),
            fills.clone(),
            &store,
            start,
            start + 5 * MINUTE_US,
            100,
            &mut unavailable,
        )
        .unwrap();
        assert!(unavailable.points.is_empty());
        assert!(unavailable.unavailable_reason.is_some());
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 5 * MINUTE_US, &bars)
            .unwrap();
        let mut repaired = TheoreticalNavTimeline::default();
        rebuild_timeline(
            &[delta],
            BTreeMap::new(),
            fills,
            &store,
            start,
            start + 5 * MINUTE_US,
            100,
            &mut repaired,
        )
        .unwrap();
        assert_eq!(output.points, repaired.points);
    }
    #[test]
    fn carried_inventory_uses_zero_fee_mark_anchor() {
        let (_dir, store, start, _) = cached_market();
        let carry = BTreeMap::from([(
            (
                "test".into(),
                "BTCUSDT".into(),
                "binance-futures".into(),
                None,
            ),
            2.0,
        )]);
        let delta = delta(start);
        let fills = (0..5)
            .map(|slice| (start + (slice as i64 + 1) * MINUTE_US, 0, slice))
            .collect();
        let mut output = TheoreticalNavTimeline::default();
        rebuild_timeline(
            &[delta],
            carry,
            fills,
            &store,
            start,
            start + 5 * MINUTE_US,
            100,
            &mut output,
        )
        .unwrap();
        let final_point = output.points.last().unwrap();
        assert!((final_point.nav_change_before_fee_quote - 25.0).abs() < 1e-10);
        assert!((final_point.estimated_trading_fee_quote - 0.102).abs() < 1e-10);
    }
    fn latest_targets(targets: BTreeMap<String, f64>) -> LatestTargets {
        LatestTargets {
            position_strategy_name: "cta_a".into(),
            venue: "binance-futures".into(),
            targets,
            received_at_us: 1,
            update_seq: 0,
        }
    }
    #[test]
    fn repeated_target_metadata_does_not_create_an_execution() {
        let previous = latest_targets(BTreeMap::from([("BTCUSDT".into(), 1.0)]));
        let mut repeated = previous.clone();
        repeated.position_strategy_name = "renamed".into();
        repeated.received_at_us = 2;
        repeated.update_seq = 4;
        assert!(!target_positions_changed(Some(&previous), &repeated));

        repeated.targets.insert("BTCUSDT".into(), 2.0);
        assert!(target_positions_changed(Some(&previous), &repeated));
    }

    #[test]
    fn persisted_float_tail_does_not_create_an_execution() {
        let previous = latest_targets(BTreeMap::from([
            ("SOPHUSDT".into(), -58_485.413_990_491_346),
            ("ORCAUSDT".into(), 404.123_456_789),
        ]));
        let mut repeated = previous.clone();
        repeated.received_at_us = 2;
        repeated
            .targets
            .insert("SOPHUSDT".into(), -58_485.413_990_491_34);
        assert!(!target_positions_changed(Some(&previous), &repeated));

        repeated.targets.insert("ORCAUSDT".into(), 404.124);
        assert!(target_positions_changed(Some(&previous), &repeated));
    }

    #[test]
    fn target_delta_is_frozen_between_distinct_vectors() {
        let previous = latest_targets(BTreeMap::from([
            ("BTCUSDT".into(), 2.0),
            ("ETHUSDT".into(), -3.0),
        ]));
        let next = latest_targets(BTreeMap::from([
            ("BTCUSDT".into(), 5.0),
            ("SOLUSDT".into(), 7.0),
        ]));
        assert_eq!(
            target_deltas(Some(&previous), &next),
            BTreeMap::from([
                ("BTCUSDT".into(), 3.0),
                ("ETHUSDT".into(), 3.0),
                ("SOLUSDT".into(), 7.0),
            ])
        );
    }

    #[test]
    fn fifo_quantity_check_scales_with_large_positions() {
        assert!(quantities_equal(100_000.0, 100_000.0 + 1e-8, 100_000.0));
        assert!(!quantities_equal(100_000.0, 100_000.0 + 1e-4, 100_000.0));
        assert!(quantities_equal(0.0, 1.82e-12, 50_000.0));
        assert!(!quantities_equal(1.0, 1.0 + 1e-8, 1.0));
    }

    #[test]
    fn open_position_keeps_accruing_pnl_between_signals() {
        let lots = VecDeque::from([
            FifoLot {
                seq: 1,
                quantity: 2.0,
                entry_price: 100.0,
            },
            FifoLot {
                seq: 2,
                quantity: 0.5,
                entry_price: 110.0,
            },
        ]);
        assert_eq!(floating_pnl_at_mark(&lots, 120.0).unwrap(), 45.0);
        assert_eq!(floating_pnl_at_mark(&lots, 90.0).unwrap(), -30.0);
    }

    #[test]
    fn fifo_realizes_long_and_keeps_the_remainder() {
        let lots = VecDeque::from([FifoLot {
            seq: 1,
            quantity: 2.0,
            entry_price: 100.0,
        }]);
        let (lots, realized, next) = apply_fifo_fill(lots, -1.5, 110.0, 2).unwrap();
        assert_eq!(realized, 15.0);
        assert_eq!(next, 2);
        assert_eq!(lots.len(), 1);
        assert_eq!(lots[0].quantity, 0.5);
    }

    #[test]
    fn fifo_crosses_from_short_to_long() {
        let lots = VecDeque::from([FifoLot {
            seq: 1,
            quantity: -1.0,
            entry_price: 100.0,
        }]);
        let (lots, realized, next) = apply_fifo_fill(lots, 1.5, 90.0, 2).unwrap();
        assert_eq!(realized, 10.0);
        assert_eq!(next, 3);
        assert_eq!(lots.len(), 1);
        assert_eq!(lots[0].quantity, 0.5);
        assert_eq!(lots[0].entry_price, 90.0);
    }

    #[test]
    fn theoretical_nav_has_before_and_after_fee_values() {
        let applied = evaluate_fill(
            SymbolState {
                next_lot_seq: 1,
                ..SymbolState::default()
            },
            VecDeque::new(),
            2.0,
            100.0,
            0.001,
        )
        .unwrap();
        assert_eq!(applied.nav_before_fee_quote, 0.0);
        assert!((applied.fee_quote - 0.2).abs() < 1e-12);
        assert!((applied.nav_after_fee_quote + 0.2).abs() < 1e-12);

        let rebate = evaluate_fill(
            SymbolState {
                next_lot_seq: 1,
                ..SymbolState::default()
            },
            VecDeque::new(),
            2.0,
            100.0,
            -0.001,
        )
        .unwrap();
        assert!((rebate.nav_after_fee_quote - 0.2).abs() < 1e-12);
    }

    #[test]
    fn streamed_ticks_and_extrema_match_the_full_sparse_curve() {
        let start = 3 * MINUTE_US;
        let end = 6 * crate::kline::DAY_US;
        let times = [start, start, start + 1, 15 * MINUTE_US, end - 1, end];
        let fills = times.map(|ts| (ts, 0, 0));
        let ticks = theoretical_ticks(start, end, &fills).collect::<Vec<_>>();
        let mut expected = (15 * MINUTE_US..end)
            .step_by((15 * MINUTE_US) as usize)
            .collect::<BTreeSet<_>>();
        expected.extend(times);
        assert_eq!(ticks, expected.into_iter().collect::<Vec<_>>());
        assert_eq!(
            theoretical_ticks(start, start, &[]).collect::<Vec<_>>(),
            [start]
        );
        let points = ticks
            .into_iter()
            .enumerate()
            .map(|(i, ts_us)| TheoreticalNavPoint {
                ts_us,
                nav_change_before_fee_quote: (i % 11) as f64,
                nav_change_after_fee_quote: (i % 3) as f64,
                estimated_trading_fee_quote: i as f64,
            })
            .collect::<Vec<_>>();
        for limit in [5, 6, 11, 200, 674, usize::MAX] {
            assert_eq!(
                sample_theoretical_points(points.iter().copied().map(Ok), points.len(), limit)
                    .unwrap(),
                downsample_points(points.clone(), limit)
            );
        }
    }

    #[test]
    fn repeated_timestamp_replaces_the_sparse_portfolio_point() {
        let mut points = vec![TheoreticalNavPoint {
            ts_us: 10,
            nav_change_before_fee_quote: 1.0,
            ..TheoreticalNavPoint::default()
        }];
        push_or_replace_point(
            &mut points,
            TheoreticalNavPoint {
                ts_us: 10,
                nav_change_before_fee_quote: 2.0,
                ..TheoreticalNavPoint::default()
            },
        );
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].nav_change_before_fee_quote, 2.0);
    }

    #[tokio::test]
    async fn indexed_nav_inventory_matches_full_history_and_repairs_late_targets() {
        let dir = tempfile::TempDir::new().unwrap();
        let archive = Arc::new(
            PositionArchive::open(crate::manager_db::ManagerDb::open(dir.path()).unwrap()).unwrap(),
        );
        let config: AppConfig =
            toml::from_str(include_str!("../config/cta-manager.example.toml")).unwrap();
        let source = config.sources[0].id.clone();
        let cache = TheoreticalTargetCache::new(Arc::new(config), archive.clone());
        let mut strategy = crate::strategy_catalog::PositionStrategy {
            strategy_name: "alpha".into(),
            targets: BTreeMap::new(),
            symbol_order_strategy_overrides: BTreeMap::new(),
            paced_twap_minutes: None,
            updated_at_us: 1,
        };
        let base = now_us().div_euclid(MINUTE_US) * MINUTE_US - crate::kline::DAY_US;
        let accounts = vec![crate::position_archive::published_account(
            &source, "alpha", 2.0,
        )];
        for index in 0..180 {
            strategy.targets.insert(
                "BTCUSD".into(),
                crate::order_config::TargetPosition {
                    clear: false,
                    qty: (index % 3) as f64,
                    signal: 0,
                },
            );
            strategy.targets.insert(
                "BTCUSDT".into(),
                crate::order_config::TargetPosition {
                    clear: false,
                    qty: (index % 11) as f64 * 0.1,
                    signal: 0,
                },
            );
            strategy.targets.insert(
                "ETHUSDT".into(),
                crate::order_config::TargetPosition {
                    clear: false,
                    qty: -(index % 7) as f64,
                    signal: 0,
                },
            );
            archive
                .append(
                    base + index * MINUTE_US,
                    &strategy,
                    Vec::new(),
                    accounts.clone(),
                )
                .unwrap();
        }
        let rates = BTreeMap::from([(source.clone(), 0.0004.into())]);
        for late in [false, true] {
            if late {
                strategy.targets.insert(
                    "BTCUSDT".into(),
                    crate::order_config::TargetPosition {
                        clear: false,
                        qty: 3.0,
                        signal: 0,
                    },
                );
                archive
                    .append(
                        base + 30 * MINUTE_US + 1,
                        &strategy,
                        Vec::new(),
                        accounts.clone(),
                    )
                    .unwrap();
            }
            let full = cache
                .query(
                    rates.clone(),
                    base + 200 * MINUTE_US,
                    &[source.clone()],
                    None,
                )
                .await
                .unwrap()
                .unwrap();
            for offset in [5, 60, 100, 185] {
                let start = base + offset * MINUTE_US + MINUTE_US / 2;
                let TargetQueryInputs {
                    deltas: actual_deltas,
                    carry: actual_carry,
                    ..
                } = cache
                    .query_inputs(
                        rates.clone(),
                        base + 200 * MINUTE_US,
                        &[source.clone()],
                        None,
                        Some(start),
                        None,
                        resolve_models(&cache.config, &[source.clone()]).unwrap(),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                let mut carry = CarriedInventory::new();
                let mut deltas = Vec::new();
                for delta in &full {
                    if delta.execution_ts_us() < start {
                        *carry.entry(delta.inventory_key()).or_default() += delta.delta_qty;
                    } else {
                        deltas.push(delta.clone());
                    }
                }
                carry.retain(|_, quantity| clean_zero(*quantity) != 0.0);
                assert_eq!(actual_deltas, deltas);
                assert_eq!(actual_carry, carry);
                for received_start in [start - MINUTE_US / 2, start] {
                    let TargetQueryInputs {
                        deltas: bounded,
                        carry: unused_carry,
                        ..
                    } = cache
                        .query_inputs(
                            rates.clone(),
                            base + 200 * MINUTE_US,
                            std::slice::from_ref(&source),
                            None,
                            None,
                            Some(received_start),
                            resolve_models(&cache.config, std::slice::from_ref(&source)).unwrap(),
                        )
                        .await
                        .unwrap()
                        .unwrap();
                    let expected: Vec<_> = full
                        .iter()
                        .filter(|delta| delta.received_at_us >= received_start)
                        .cloned()
                        .collect();
                    assert_eq!(bounded, expected);
                    assert!(unused_carry.is_empty());
                }
            }
        }
    }
}

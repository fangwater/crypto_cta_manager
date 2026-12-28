//! Manager-owned daily FIFO restart points. Exec stores are always read-only.
use super::*;
use crate::manager_db::ManagerDb;
use rocksdb::{Direction, IteratorMode, WriteBatch};
use sha2::{Digest, Sha256};

pub const CF: &str = "nav_fifo_daily";
/// Longest span treated as a recent query, for result reuse and price blocks.
pub const RECENT_QUERY_US: i64 = 7 * DAY_US;
/// Fills kept in RAM, extended back to the preceding Shanghai midnight. This is
/// exactly what the oldest FIFO checkpoint of a one-day query needs. Everything
/// older is read from Exec on demand, so volume cannot fill memory with a week.
pub(super) const FILL_WINDOW_US: i64 = DAY_US + CHECKPOINT_US;
const DAY_US: i64 = crate::funding_daily::DAY_US;
use crate::funding_daily::day_start;

pub(super) mod rebuild;

fn oldest_checkpoint(through: i64) -> i64 {
    // The full 1D window ends at a closed minute, often just before a
    // six-hour boundary. Reserve one of the four slots for its opening.
    checkpoint_start(through) - DAY_US - CHECKPOINT_US
}

#[derive(Clone, Copy)]
pub(super) struct RecentCheckpoints<'a> {
    pub oldest: i64,
    pub recovery: Option<&'a DailyEntry>,
}

#[derive(Debug)]
pub(super) struct FullHistoryRequired;
impl std::fmt::Display for FullHistoryRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("full NAV fill rebuild required")
    }
}
impl std::error::Error for FullHistoryRequired {}

// Historical replays, cold builds and large theoretical queries share one
// memory budget. A blocking worker retains its permit after HTTP cancellation.
static REPLAY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
// At most one bounded 1D strategy projection or small target increment.
// No full index build, retention work or historical FIFO scan can use it.
static DAY_THEORY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
pub(crate) struct ReplayGuard {
    pub(crate) day_theory: bool,
    _permit: tokio::sync::SemaphorePermit<'static>,
}

impl Drop for ReplayGuard {
    fn drop(&mut self) {
        if self.day_theory {
            return;
        }
        // Long replays free many small allocations across glibc arenas. Return
        // those already-free pages before another replay takes the memory budget.
        // Live recent history and open FIFO lots remain allocated and untouched.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        unsafe {
            unsafe extern "C" {
                fn malloc_trim(pad: usize) -> std::ffi::c_int;
            }
            malloc_trim(0);
        }
    }
}

pub(crate) fn replay_lock() -> ReplayGuard {
    futures_executor::block_on(replay_lock_async())
}

pub(crate) async fn day_theory_lock_async() -> ReplayGuard {
    ReplayGuard {
        day_theory: true,
        _permit: DAY_THEORY
            .acquire()
            .await
            .expect("day theory semaphore is never closed"),
    }
}

pub(crate) async fn replay_lock_async() -> ReplayGuard {
    ReplayGuard {
        day_theory: false,
        _permit: REPLAY
            .acquire()
            .await
            .expect("NAV replay semaphore is never closed"),
    }
}

#[derive(Clone)]
pub struct DailyFifoStore(pub(super) ManagerDb);
impl std::fmt::Debug for DailyFifoStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DailyFifoStore")
            .field(&self.0.path())
            .finish()
    }
}
#[derive(Serialize, Deserialize)]
pub(super) struct DailyEntry {
    source_id: String,
    boundary_us: i64,
    input_fingerprint: String,
    #[serde(default)]
    history_revision: u64,
    uniform_scan_from: Option<Vec<u8>>,
    account: TimelineSourceState,
    strategy: TimelineSourceState,
}

impl DailyEntry {
    pub(super) fn checkpoint(
        &self,
        source: &CachedTimelineSource,
        allocation: bool,
    ) -> Arc<FifoCheckpoint> {
        Arc::new(FifoCheckpoint {
            ts_us: self.boundary_us,
            next_fill: fill_partition_point(&source.prepared.fill_events, |f| {
                f.fill_ts_us() < self.boundary_us
            }),
            state: if allocation {
                &self.strategy
            } else {
                &self.account
            }
            .clone(),
        })
    }
}

impl DailyFifoStore {
    pub fn open(db: ManagerDb) -> Result<Self> {
        db.ensure_column_family(CF)?;
        Ok(Self(db))
    }
    fn prefix(source: &str) -> Result<Vec<u8>> {
        anyhow::ensure!(
            !source.is_empty() && !source.contains('\0'),
            "invalid FIFO source id"
        );
        let mut key = source.as_bytes().to_vec();
        key.push(0);
        Ok(key)
    }
    fn key(source: &str, boundary: i64) -> Result<Vec<u8>> {
        anyhow::ensure!(
            boundary > 0 && day_start(boundary) == boundary,
            "invalid FIFO day boundary"
        );
        let mut key = Self::prefix(source)?;
        key.extend_from_slice(&boundary.to_be_bytes());
        Ok(key)
    }
    fn fingerprint(cache: &NavTimelineCache, id: &str) -> Result<String> {
        let source = cache
            .config
            .sources
            .iter()
            .find(|s| s.id == id)
            .context("missing FIFO source")?;
        let mut hash = Sha256::new();
        hash.update(serde_json::to_vec(&cache.inputs[&(id.to_owned(), false)])?);
        hash.update(serde_json::to_vec(&cache.inputs[&(id.to_owned(), true)])?);
        hash.update(source.rocksdb_path.to_string_lossy().as_bytes());
        hash.update(cache.histories[id].checkpoint_epoch.to_be_bytes());
        hash.update(
            cache.histories[id]
                .source_identity
                .as_deref()
                .unwrap_or_default(),
        );
        Ok(hex::encode(hash.finalize()))
    }
    fn load(&self, cache: &NavTimelineCache, id: &str, before: i64) -> Result<Option<DailyEntry>> {
        let day = day_start(before);
        if day <= 0 {
            return Ok(None);
        }
        let prefix = Self::prefix(id)?;
        let key = Self::key(id, day)?;
        let cf = self.0.db().cf_handle(CF).context("daily FIFO CF missing")?;
        let fingerprint = Self::fingerprint(cache, id)?;
        for item in self
            .0
            .db()
            .iterator_cf(&cf, IteratorMode::From(&key, Direction::Reverse))
        {
            let (key, bytes) = item?;
            if !key.starts_with(&prefix) {
                break;
            }
            let entry: DailyEntry =
                rmp_serde::from_slice(&bytes).context("invalid daily FIFO state")?;
            anyhow::ensure!(
                entry.source_id == id && Self::key(id, entry.boundary_us)? == key.as_ref(),
                "daily FIFO identity mismatch"
            );
            // A reader can outlive the refresh which repaired a late fill.
            // Fall back to an earlier opening if this one already includes it.
            if entry.input_fingerprint == fingerprint
                && entry.history_revision <= cache.histories[id].revision
            {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }
    fn invalidate(&self, id: &str, from: i64) -> Result<()> {
        let prefix = Self::prefix(id)?;
        let cf = self.0.db().cf_handle(CF).context("daily FIFO CF missing")?;
        let mut batch = WriteBatch::default();
        for item in self
            .0
            .db()
            .iterator_cf(&cf, IteratorMode::From(&prefix, Direction::Forward))
        {
            let (key, _) = item?;
            if !key.starts_with(&prefix) {
                break;
            }
            let ts = key
                .get(prefix.len()..)
                .and_then(|v| <[u8; 8]>::try_from(v).ok())
                .map(i64::from_be_bytes)
                .context("invalid FIFO key")?;
            // State is strictly before the boundary: a fill exactly at `from`
            // changes the next day, not that day's opening state.
            if ts > from {
                batch.delete_cf(&cf, key);
            }
        }
        self.0.db().write(batch)?;
        Ok(())
    }
    fn persist(&self, cache: &NavTimelineCache, id: &str, through: i64) -> Result<()> {
        self.persist_with_cursors(cache, id, through, None)
    }

    fn persist_with_cursors(
        &self,
        cache: &NavTimelineCache,
        id: &str,
        through: i64,
        cursors: Option<&BTreeMap<i64, Vec<u8>>>,
    ) -> Result<()> {
        let account = &cache.sources[&(id.to_owned(), false)];
        let strategy = &cache.sources[&(id.to_owned(), true)];
        let first = [account, strategy]
            .into_iter()
            .filter_map(|s| s.prepared.snapshot_ts_us.or(s.report.first_fill_ts_us))
            .min();
        let Some(first) = first else {
            return Ok(());
        };
        let fingerprint = Self::fingerprint(cache, id)?;
        let mut day = self
            .load(cache, id, through)?
            .map_or(day_start(first) + DAY_US, |e| e.boundary_us + DAY_US);
        let cf = self.0.db().cf_handle(CF).context("daily FIFO CF missing")?;
        while day <= through {
            // No approximate or partial state is ever published.
            let entry = DailyEntry {
                source_id: id.to_owned(),
                boundary_us: day,
                input_fingerprint: fingerprint.clone(),
                history_revision: cache.histories[id].revision,
                uniform_scan_from: cursors
                    .and_then(|c| c.range(day..).next().map(|(_, key)| key.clone()))
                    .or_else(|| {
                        cursors
                            .is_none()
                            .then(|| {
                                cache.histories[id]
                                    .events
                                    .iter()
                                    .filter(|e| fifo_ts_us(e) >= day)
                                    .map(|e| e.record_key().as_bytes().to_vec())
                                    .min()
                            })
                            .flatten()
                    })
                    .or_else(|| {
                        cache.histories[id]
                            .read_limits
                            .get(crate::model::UNIFORM_ORDERS_CF)
                            .cloned()
                            .flatten()
                    }),
                account: account.state_before(day)?,
                strategy: strategy.state_before(day)?,
            };
            let mut options = rocksdb::WriteOptions::default();
            options.set_sync(true);
            self.0.db().put_cf_opt(
                &cf,
                Self::key(id, day)?,
                rmp_serde::to_vec_named(&entry)?,
                &options,
            )?;
            day += DAY_US;
        }
        Ok(())
    }
}

impl CachedTimelineSource {
    pub(super) fn preserve_fill_range(&mut self, old: &Self) {
        self.report.first_fill_ts_us = self
            .report
            .first_fill_ts_us
            .into_iter()
            .chain(old.report.first_fill_ts_us)
            .min();
        self.report.last_fill_ts_us = self.report.last_fill_ts_us.max(old.report.last_fill_ts_us);
        self.retained_from_us = old.retained_from_us;
    }

    fn state_before(&self, ts: i64) -> Result<TimelineSourceState> {
        let cp = self.checkpoints.iter().rev().find(|cp| cp.ts_us <= ts);
        anyhow::ensure!(
            self.retained_from_us.is_none() || cp.is_some(),
            "FIFO state predates retained history"
        );
        let mut state = cp
            .map(|cp| cp.state.clone())
            .unwrap_or_else(|| TimelineSourceState {
                allocations: self.prepared.allocations.clone(),
                next_allocation: 0,
                source_id: self.end_state.source_id.clone(),
                fee_rates: self.end_state.fee_rates.clone(),
                snapshot_ts_us: self.prepared.snapshot_ts_us,
                pending_initial_states: self
                    .prepared
                    .snapshot_ts_us
                    .map(|_| self.prepared.initial_states.clone()),
                pending_initial_strategy_states: self
                    .prepared
                    .snapshot_ts_us
                    .map(|_| self.prepared.initial_strategy_states.clone()),
                states: im::OrdMap::new(),
                strategy_states: im::OrdMap::new(),
                latest_marks: im::OrdMap::new(),
                strategy_allocation_active: self.prepared.strategy_allocation_active,
            });
        let mut fills = self.prepared.fill_events.focus();
        for index in cp.map_or(0, |c| c.next_fill)..fills.len() {
            let fill = fills.index(index);
            if fill.fill_ts_us() >= ts {
                break;
            }
            state.apply_fill(fill)?;
        }
        state.activate_snapshot_at(ts);
        state.advance_allocations(ts, false)?;
        Ok(state)
    }
    fn retain_since(&mut self, boundary: i64, through: i64) -> Result<()> {
        let newest = checkpoint_start(through);
        let oldest = oldest_checkpoint(through).max(boundary);
        let state = self.state_before(oldest)?;
        let skip = fill_partition_point(&self.prepared.fill_events, |f| f.fill_ts_us() < boundary);
        self.prepared.fill_events = self.prepared.fill_events.skip(skip);
        self.checkpoints = std::iter::once(Arc::new(FifoCheckpoint {
            ts_us: oldest,
            next_fill: fill_partition_point(&self.prepared.fill_events, |f| {
                f.fill_ts_us() < oldest
            }),
            state,
        }))
        .chain(
            self.checkpoints
                .iter()
                // Keep the three most recent six-hour slots plus the day
                // opening above. Gaps use the same sorted in-memory fills.
                .filter(|cp| {
                    cp.ts_us > oldest && (newest - 2 * CHECKPOINT_US..=newest).contains(&cp.ts_us)
                })
                .map(|cp| {
                    Arc::new(FifoCheckpoint {
                        ts_us: cp.ts_us,
                        next_fill: cp.next_fill - skip,
                        state: cp.state.clone(),
                    })
                }),
        )
        .collect();
        self.next_checkpoint = self
            .next_checkpoint
            .max(Some(next_checkpoint_after(oldest)));
        self.retained_from_us = Some(boundary);
        Ok(())
    }
}

// JSON's object keys cannot represent symbol/venue tuples. Store pairs without
// changing the in-memory persistent maps used for cheap FIFO checkpoint clones.
pub(super) mod ordered_map {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    pub fn serialize<K: Serialize + Ord + Clone, V: Serialize + Clone, S: Serializer>(
        value: &im::OrdMap<K, V>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value.iter().collect::<Vec<_>>().serialize(s)
    }
    pub fn deserialize<
        'de,
        K: Deserialize<'de> + Ord + Clone,
        V: Deserialize<'de> + Clone,
        D: Deserializer<'de>,
    >(
        d: D,
    ) -> Result<im::OrdMap<K, V>, D::Error> {
        Ok(Vec::<(K, V)>::deserialize(d)?.into_iter().collect())
    }
}
pub(super) mod optional_map {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;
    pub fn serialize<K: Serialize + Ord, V: Serialize, S: Serializer>(
        value: &Option<BTreeMap<K, V>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .as_ref()
            .map(|v| v.iter().collect::<Vec<_>>())
            .serialize(s)
    }
    pub fn deserialize<
        'de,
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    >(
        d: D,
    ) -> Result<Option<BTreeMap<K, V>>, D::Error> {
        Ok(Option::<Vec<(K, V)>>::deserialize(d)?.map(|v| v.into_iter().collect()))
    }
}

pub(super) fn load_history_window(
    source: &SourceConfig,
    from: Option<i64>,
    limits: Option<&BTreeMap<String, Option<Vec<u8>>>>,
) -> Result<NavSourceHistory> {
    load_history_window_from(
        source,
        from.unwrap_or(i64::MIN)..=i64::MAX,
        limits,
        None,
        None,
        None,
    )
}

pub(super) fn load_history_for(
    source: &SourceConfig,
    history: &NavSourceHistory,
    from: Option<i64>,
    uniform_start: Option<Vec<u8>>,
) -> Result<NavSourceHistory> {
    load_frozen_range(
        source,
        history,
        from.unwrap_or(i64::MIN)..=i64::MAX,
        uniform_start,
    )
}

fn load_frozen_range(
    source: &SourceConfig,
    history: &NavSourceHistory,
    window: std::ops::RangeInclusive<i64>,
    uniform_start: Option<Vec<u8>>,
) -> Result<NavSourceHistory> {
    let loaded = load_history_window_from(
        source,
        window,
        Some(&history.read_limits),
        uniform_start,
        None,
        Some(history.source_revision),
    )?;
    anyhow::ensure!(
        loaded.source_identity == history.source_identity,
        "Exec database changed after the requested NAV generation"
    );
    Ok(loaded)
}

pub(super) fn load_fill_history(
    source: &SourceConfig,
    symbols: &[String],
) -> Result<NavSourceHistory> {
    load_history_window_from(source, i64::MIN..=i64::MAX, None, None, Some(symbols), None)
}

fn load_history_window_from(
    source: &SourceConfig,
    window: std::ops::RangeInclusive<i64>,
    limits: Option<&BTreeMap<String, Option<Vec<u8>>>>,
    uniform_start: Option<Vec<u8>>,
    fill_symbols: Option<&[String]>,
    revision: Option<u64>,
) -> Result<NavSourceHistory> {
    if !source.rocksdb_path.join("CURRENT").is_file() {
        return Ok(NavSourceHistory::default());
    }
    let requests = NAV_HISTORY_COLUMN_FAMILIES
        .iter()
        .map(|cf| {
            (
                cf.to_string(),
                if *cf == crate::model::UNIFORM_ORDERS_CF {
                    uniform_start.clone()
                } else {
                    None
                },
            )
        })
        .collect::<Vec<_>>();
    let mut events = im::Vector::new();
    let mut roles = LiquidityByOrder::new();
    let mut wanted = BTreeSet::new();
    let mut metadata = HistoryMetadata::default();
    let scan = rocks_source::visit_uniform_history(
        &source.rocksdb_path,
        &requests,
        rocks_source::UniformScanOptions {
            limits,
            revision,
            legacy_fills: false,
        },
        |cf, key, value| {
            if cf == crate::model::UNIFORM_ORDERS_CF {
                let event: Arc<NavEvent> = decode_uniform_order(key, value)?.into();
                metadata.observe(&event);
                if event.amount_update != 0.0
                    && (fill_symbols.is_none_or(|symbols| {
                        symbols.is_empty()
                            || symbols.contains(&crate::exec_routing::target_symbol(
                                &event.symbol,
                                event.venue_code,
                            ))
                    }))
                    && window.contains(&fifo_ts_us(&event))
                {
                    let legacy = event.fill_liquidity.is_none();
                    if legacy {
                        wanted.insert(event.liquidity_key());
                    }
                    events.push_back(event);
                    return Ok(legacy);
                }
            } else {
                let event = decode_trade_update(key, value)?;
                let k = (
                    crate::exec_routing::target_symbol(&event.symbol, event.venue_code).into(),
                    event.venue_code,
                    event.client_order_id,
                );
                if wanted.contains(&k) {
                    merge_liquidity_event(&mut roles, &mut BTreeSet::new(), event);
                }
            }
            Ok(false)
        },
    )?
    .context("uniform history changed after the requested NAV generation")?;
    anyhow::ensure!(
        scan.heads.contains_key(crate::model::UNIFORM_ORDERS_CF),
        "missing uniform_orders"
    );
    let events = events
        .into_iter()
        .map(|mut event| {
            if event.fill_liquidity.is_none() {
                Arc::make_mut(&mut event).report_liquidity =
                    roles.get(&event.liquidity_key()).copied().map(joined_role);
            }
            event
        })
        .collect();
    let mut history = NavSourceHistory {
        events,
        liquidity_by_order: Default::default(),
        read_limits: limits.cloned().unwrap_or(scan.heads),
        source_identity: std::fs::read(source.rocksdb_path.join("IDENTITY")).ok(),
        source_revision: scan.revision,
        ..Default::default()
    };
    metadata.attach(&mut history);
    Ok(history)
}

impl NavSourceHistory {
    pub(crate) fn symbol_index_events(&self) -> impl Iterator<Item = &NavEvent> {
        // A retained history already observed every order, including non-fills.
        self.symbol_index_events
            .iter()
            .chain(
                self.retained_from_us
                    .is_none()
                    .then_some(&self.events)
                    .into_iter()
                    .flatten(),
            )
            .map(AsRef::as_ref)
    }

    fn retain_since(&mut self, boundary: i64) {
        // Both full and incremental reads attach HistoryMetadata before trimming.
        // On a normal poll the existing vector already meets the same Shanghai
        // boundary. Keep its persistent chunks shared with the previous generation.
        let changed = self.change.take();
        if self.retained_from_us != Some(boundary)
            || changed.as_ref().is_some_and(|c| {
                c.events
                    .iter()
                    .any(|e| fifo_ts_us(e) < boundary && e.event_ts_us < boundary)
            })
        {
            self.events = self
                .events
                .iter()
                .filter(|e| fifo_ts_us(e) >= boundary || e.event_ts_us >= boundary)
                .cloned()
                .collect();
        }
        // Live readers join roles onto the fills, leaving this map empty.
        if !self.liquidity_by_order.is_empty() {
            let keys = self
                .events
                .iter()
                .map(|e| e.liquidity_key())
                .collect::<BTreeSet<_>>();
            self.liquidity_by_order = self
                .liquidity_by_order
                .iter()
                .filter(|(k, _)| keys.contains(*k))
                .map(|(k, v)| (k.clone(), *v))
                .collect();
        }
        self.retained_from_us = Some(boundary);
    }
}

impl NavTimelineCache {
    fn retain_recent_fifo(&mut self, id: &str, boundary: i64, through: i64) -> Result<()> {
        let account = (id.to_owned(), false);
        let strategy = (id.to_owned(), true);
        let shared = Arc::ptr_eq(&self.sources[&account], &self.sources[&strategy]);
        Arc::make_mut(self.sources.get_mut(&account).unwrap()).retain_since(boundary, through)?;
        if shared {
            self.sources
                .insert(strategy, self.sources[&account].clone());
        } else {
            Arc::make_mut(self.sources.get_mut(&strategy).unwrap())
                .retain_since(boundary, through)?;
        }
        Ok(())
    }

    /// Build one account at a time, then discard its old event arrays before
    /// reading the next. Only immutable FIFO lots and the recent tail stay in RAM.
    pub fn refresh_daily(
        config: AppConfig,
        snapshots: Arc<SourcePositionSnapshots>,
        strategies: Arc<SourceStrategyPositionSnapshots>,
        allocations: &BTreeMap<String, Arc<Vec<allocation::AllocationSnapshot>>>,
        store: &mut NavHistoryStore,
        previous: Option<&Self>,
        daily: Arc<DailyFifoStore>,
        now: i64,
    ) -> Result<Self> {
        let _budget = replay_lock();
        let boundary = day_start(now - FILL_WINDOW_US);
        let mut sources = BTreeMap::new();
        let mut inputs = BTreeMap::new();
        let mut histories = BTreeMap::new();
        let mut funding_fingerprints = BTreeMap::new();
        let mut funding_prefixes = BTreeMap::new();
        // Publish incremental cursors with their corresponding timeline generation.
        // A later source can fail during catch-up. Advancing earlier cursors would
        // skip their pending delta on retry and force unrelated full replays.
        // The event and legacy-fill collections share their immutable nodes.
        let mut staged = BTreeMap::new();
        for source in config.sources.iter().filter(|s| s.enabled) {
            let mut scoped = config.clone();
            scoped.sources.retain(|s| s.id == source.id);
            // Refresh only this source without removing other incremental readers.
            let state = staged
                .entry(source.id.clone())
                .or_insert_with(|| store.sources.get(&source.id).cloned().unwrap_or_default());
            let present = source.rocksdb_path.join("CURRENT").is_file();
            let cold = present && (state.db_identity.is_none() || state.full_rebuild_required);
            if !source.rocksdb_path.join("CURRENT").is_file() {
                *state = IncrementalSourceHistory::default();
            } else if !cold {
                state.refresh_source_inner(source, false)?;
            }
            let mut history = state.history.clone();
            history.allocations = allocations.get(&source.id).cloned().unwrap_or_default();
            let old = previous.and_then(|p| p.sources.get(&(source.id.clone(), true)));
            let changed_from = history.change.as_ref().and_then(|c| {
                c.events
                    .iter()
                    // NEW/cancel rows do not change FIFO or a daily boundary.
                    // Keep invalid negative/non-finite quantities on the normal
                    // validation path rather than silently treating them as zero.
                    .filter(|e| e.amount_update != 0.0)
                    .map(|e| fifo_ts_us(e))
                    .chain(c.earliest_liquidity_fill_ts_us)
                    .min()
            });
            let mut needs_full = cold
                || state.full_rebuild_required
                || old.is_none()
                || !source.rocksdb_path.join("CURRENT").is_file()
                || previous.is_some_and(|p| {
                    p.histories.get(&source.id).is_none_or(|h| {
                        h.revision != history.revision
                            && history
                                .change
                                .as_ref()
                                .is_none_or(|change| change.previous_revision != h.revision)
                    })
                })
                || changed_from.is_some_and(|ts| {
                    old.and_then(|s| s.retained_from_us)
                        .is_some_and(|retained| ts < retained)
                        || old.is_some_and(|s| {
                            // A retained FIFO checkpoint can replay ordinary
                            // out-of-order fills. Audited ownership corrections
                            // still require their original full preconditions.
                            s.prepared
                                .allocations
                                .last()
                                .is_some_and(|a| ts <= a.snapshot_ts_us)
                        })
                })
                || previous.is_some_and(|p| {
                    [false, true].iter().any(|mode| {
                        p.inputs.get(&(source.id.clone(), *mode)).is_none_or(|i| {
                            i.attribution != attribution::fingerprint(source)
                                || i.fees
                                    != source.nav_fee_rates().unwrap_or_else(|_| i.fees.clone())
                                || i.snapshot != snapshots.get(&source.id).cloned()
                                || i.strategy
                                    != mode
                                        .then(|| strategies.get(&source.id).cloned())
                                        .flatten()
                                        .filter(|s| {
                                            snapshots.get(&source.id).is_none_or(|a| {
                                                s.snapshot_ts_us >= a.snapshot_ts_us
                                            })
                                        })
                                || i.allocations != history.allocations
                        })
                    })
                });
            // An amendment inside the hot fill tail may predate all four RAM
            // checkpoints. Seed just this repair from its preceding disk day.
            let mut recovery = None;
            if !needs_full
                && let (Some(previous), Some(old), Some(ts)) = (previous, old, changed_from)
                && old.checkpoints.first().is_some_and(|cp| ts < cp.ts_us)
            {
                recovery = daily.load(previous, &source.id, ts)?.filter(|entry| {
                    old.retained_from_us
                        .is_some_and(|from| entry.boundary_us >= from)
                });
                needs_full = recovery.is_none();
            }
            if needs_full && !present {
                info!(source_id=%source.id, changed_from_us=?changed_from,
                    retained_from_us=?old.and_then(|s| s.retained_from_us),
                    history_revision=history.revision,
                    "rebuilding full NAV source history");
                daily.invalidate(&source.id, i64::MIN)?;
                if history.retained_from_us.is_some() {
                    *state = IncrementalSourceHistory::default();
                    state.refresh_source(source)?;
                    history = state.history.clone();
                    history.allocations = allocations.get(&source.id).cloned().unwrap_or_default();
                }
            } else if let Some(from) = changed_from {
                daily.invalidate(&source.id, from)?;
            }
            let attempt = if needs_full && present {
                Err(FullHistoryRequired.into())
            } else {
                Self::refresh_inner(
                    scoped,
                    snapshots.clone(),
                    strategies.clone(),
                    Arc::new(BTreeMap::from([(source.id.clone(), history)])),
                    if needs_full { None } else { previous },
                    Some(RecentCheckpoints {
                        oldest: oldest_checkpoint(now),
                        recovery: recovery.as_ref(),
                    }),
                )
            };
            let mut built = match attempt {
                Ok(built) => built,
                Err(error) if error.is::<FullHistoryRequired>() => {
                    info!(source_id=%source.id, changed_from_us=?changed_from, "starting bounded NAV fill rebuild");
                    let (built, next, _) = rebuild::build(
                        config.clone(),
                        source,
                        snapshots.clone(),
                        strategies.clone(),
                        allocations.get(&source.id).cloned().unwrap_or_default(),
                        daily.clone(),
                        now,
                    )?;
                    *state = next;
                    histories.insert(source.id.clone(), built.histories[&source.id].clone());
                    sources.extend(built.sources);
                    inputs.extend(built.inputs);
                    funding_fingerprints.extend(built.funding_fingerprints);
                    funding_prefixes.extend(built.funding_prefixes);
                    continue;
                }
                Err(error) => return Err(error),
            };
            // Daily funding fingerprints are small immutable metadata. Reuse
            // completed days; do not reload every old fill on each dashboard poll.
            let first = built.start_ts_us(&source.id, now, true);
            let cutoffs = first
                .map(|first| {
                    (day_start(first)..day_start(now))
                        .step_by(DAY_US as usize)
                        .map(|day| day + DAY_US - 1)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let prefixes = funding_estimate::DailyPrefixes::refresh(
                &built.sources[&(source.id.clone(), true)].prepared,
                &cutoffs,
                previous
                    .and_then(|p| p.funding_prefixes.get(&source.id))
                    .filter(|_| !needs_full)
                    .map(AsRef::as_ref),
                changed_from,
            )?;
            funding_fingerprints.insert(source.id.clone(), Arc::new(prefixes.fingerprints()));
            funding_prefixes.insert(source.id.clone(), Arc::new(prefixes));
            daily.persist(&built, &source.id, now)?;
            built.retain_recent_fifo(&source.id, boundary, now)?;
            let prune_legacy = state.history.retained_from_us != Some(boundary)
                || state.history.change.as_ref().is_some_and(|change| {
                    change
                        .events
                        .iter()
                        .any(|e| e.fill_liquidity.is_none() && fifo_ts_us(e) < boundary)
                });
            state.history.retain_since(boundary);
            if prune_legacy {
                state.legacy_fill_times = state
                    .legacy_fill_times
                    .iter()
                    .filter(|(_, ts)| **ts >= boundary)
                    .map(|(k, v)| (k.clone(), *v))
                    .collect();
            }
            let mut compact = state.history.clone();
            compact.allocations = allocations.get(&source.id).cloned().unwrap_or_default();
            tracing::debug!(source_id=%source.id, retained_from_us=boundary, cached_events=compact.events.len(),
                cached_account_fills=built.sources[&(source.id.clone(),false)].prepared.fill_events.len(),
                cached_strategy_fills=built.sources[&(source.id.clone(),true)].prepared.fill_events.len(),
                "retained recent FIFO history; daily boundaries persisted in Manager");
            histories.insert(source.id.clone(), compact);
            sources.extend(built.sources);
            inputs.extend(built.inputs);
        }
        daily.0.log_memory();
        rocks_source::log_reader_memory();
        crate::manager_db::log_process_memory();
        store.sources = staged;
        Ok(Self {
            config,
            snapshots,
            strategy_snapshots: strategies,
            histories: Arc::new(histories),
            sources,
            inputs,
            results: Arc::new(crate::analysis::QueryCache::new(4)),
            mark_plans: Arc::new(crate::analysis::QueryCache::new(4)),
            pending_priced: Default::default(),
            aggregate_store: Some(daily.clone()),
            daily: Some(daily),
            funding_fingerprints,
            funding_prefixes,
        })
    }
    pub fn histories(&self) -> Arc<NavSourceHistories> {
        self.histories.clone()
    }

    pub(super) fn needs_history(&self, ids: &[String], start: Option<i64>) -> bool {
        self.daily.is_some()
            && self.sources.iter().any(|((id, _), s)| {
                (ids.is_empty() || ids.contains(id))
                    && s.checkpoints
                        .first()
                        .is_some_and(|cp| start.is_none_or(|ts| ts < cp.ts_us))
            })
    }
    /// A temporary prepared-only view. Reuse the frozen recent FIFO suffix across
    /// both pricing passes. The caller owns the replay budget until the view drops.
    pub(super) fn restore_window(
        &self,
        ids: &[String],
        start: Option<i64>,
        end: i64,
        allocation: bool,
    ) -> Result<Self> {
        self.restore_window_with_lookback(ids, start, end, allocation, 0)
    }

    pub(super) fn restore_window_with_lookback(
        &self,
        ids: &[String],
        start: Option<i64>,
        end: i64,
        allocation: bool,
        lookback_us: i64,
    ) -> Result<Self> {
        self.restore_inner(ids, start, end, allocation, lookback_us, None)
    }

    pub(super) fn restore_timeline(
        &self,
        request: &NavTimelineRequest,
        allocation: bool,
        ends: &[i64],
    ) -> Result<Self> {
        let tick = request.tick_interval_us.unwrap_or(NAV_TICK_INTERVAL_US);
        let plan = if !self.config.dashboard.agg_trade_sources.is_empty()
            && tick > 0
            && tick % crate::agg_trade::BUCKET_US == 0
        {
            Some((self.resolve_timeline_window(request, allocation)?.0, ends))
        } else {
            None
        };
        self.restore_inner(
            &request.selected_source_ids,
            request.start_ts_us,
            request.end_ts_us,
            allocation,
            0,
            plan,
        )
    }

    fn restore_inner(
        &self,
        ids: &[String],
        start: Option<i64>,
        end: i64,
        allocation: bool,
        lookback_us: i64,
        timeline: Option<(i64, &[i64])>,
    ) -> Result<Self> {
        let mut config = self.config.clone();
        config
            .sources
            .retain(|s| s.enabled && (ids.is_empty() || ids.contains(&s.id)));
        let mut sources = BTreeMap::new();
        for source in &config.sources {
            let entry = match (&self.daily, start) {
                (Some(store), Some(start)) => store.load(self, &source.id, start)?,
                _ => None,
            };
            let from = entry.as_ref().map(|e| e.boundary_us);
            let current = &self.histories[&source.id];
            anyhow::ensure!(
                current.source_identity == std::fs::read(source.rocksdb_path.join("IDENTITY")).ok(),
                "Exec database changed; wait for dashboard refresh"
            );
            let source_key = (source.id.clone(), allocation);
            let old = &self.sources[&source_key];
            // Funding counts nearby fills on both sides of midnight. Include
            // them for diagnostics while keeping the exact FIFO opening state.
            let opening = from.unwrap_or(i64::MIN);
            let begin = opening.min(start.unwrap_or(opening).saturating_sub(lookback_us));
            let cold_end = old
                .retained_from_us
                .map_or(end, |boundary| end.min(boundary.saturating_sub(1)));
            let has_cold =
                begin <= cold_end && old.report.first_fill_ts_us.is_some_and(|ts| ts <= cold_end);
            let mut prepared = old.prepared.clone();
            prepared.fill_events.clear();
            let projection = if has_cold
                && config.dashboard.agg_trade_sources.contains(&source.id)
                && let Some((start, ends)) = timeline
                && let Some(generation) = current.cold_generation
                && let Some(store) = &self.aggregate_store
                && current.source_identity.is_some()
            {
                use crate::agg_trade::{BUCKET_US, Slot};
                let from_grid =
                    start.saturating_add(BUCKET_US - 1).div_euclid(BUCKET_US) * BUCKET_US;
                let window = from_grid..cold_end.saturating_add(1);
                let cuts = ends
                    .iter()
                    .copied()
                    .filter(|t| window.contains(t))
                    .collect::<Vec<_>>();
                let mut input = Sha256::new()
                    .chain_update(b"cold-fifo-5m-v2")
                    .chain_update(generation)
                    .chain_update(DailyFifoStore::fingerprint(self, &source.id)?)
                    .chain_update(rmp_serde::to_vec(&(
                        &source.id,
                        current.source_revision,
                        allocation,
                        begin,
                        cold_end,
                        from_grid,
                        &cuts,
                    ))?);
                // Older slots included the manifest digest but cached raw owners.
                // Retire only those spans, leaving unaffected sources warm.
                if self.inputs[&source_key].attribution.is_some() {
                    input.update(b"projected-owners");
                }
                Some((Slot::history(&store.0, input), window, cuts))
            } else {
                None
            };
            if let Some(events) = projection.as_ref().and_then(|(slot, _, _)| slot.read()) {
                // The cached span is tied to the frozen prefix. Reject in-place
                // rewrites in the same caught-up secondary as ordinary scans.
                rocks_source::check_uniform_revision(
                    &source.rocksdb_path,
                    current.source_revision,
                )?;
                anyhow::ensure!(
                    current.source_identity
                        == std::fs::read(source.rocksdb_path.join("IDENTITY")).ok(),
                    "Exec database changed after the requested NAV generation"
                );
                prepared.cold_events = Arc::new(events);
            } else if has_cold {
                let cursor = if begin < opening
                    && let Some(store) = &self.daily
                {
                    store
                        .load(self, &source.id, begin)?
                        .and_then(|e| e.uniform_scan_from)
                } else {
                    entry.as_ref().and_then(|e| e.uniform_scan_from.clone())
                };
                let cold = load_frozen_range(source, current, begin..=cold_end, cursor)?;
                for event in cold
                    .events
                    .into_iter()
                    .filter(|event| event.amount_update > 0.0)
                {
                    if prepared
                        .snapshot_ts_us
                        .is_some_and(|ts| fifo_ts_us(&event) <= ts)
                    {
                        continue;
                    }
                    if let Some(mut fill) =
                        PreparedFill::prepare(source, &event, &cold.liquidity_by_order)?
                    {
                        fill.attribute_initial_position(
                            prepared.strategy_allocation_active,
                            &prepared.initial_states,
                        );
                        prepared.fill_events.push_back(fill);
                    }
                }
                prepared.fill_events.sort_by(fill_order);
                if let Some((slot, window, cuts)) = projection
                    && let Some(store) = &self.aggregate_store
                {
                    let state = match &entry {
                        Some(e) if allocation => e.strategy.clone(),
                        Some(e) => e.account.clone(),
                        None => initial_timeline_state(source, &prepared)?,
                    };
                    if let Some(events) =
                        aggregate::compress(&store.0, state, &prepared.fill_events, window, &cuts)?
                    {
                        slot.save(&events);
                        prepared.cold_events = Arc::new(events);
                        prepared.fill_events.clear();
                    }
                }
            }
            if let Some(boundary) = old.retained_from_us {
                let hot = &old.prepared.fill_events;
                let first = fill_partition_point(hot, |f| f.fill_ts_us() < begin.max(boundary));
                let last = fill_partition_point(hot, |f| f.fill_ts_us() <= end);
                if first < last {
                    // im::Vector shares interior chunks and the original events.
                    prepared.fill_events.append(hot.take(last).skip(first));
                }
            }
            let checkpoints = entry
                .map(|entry| {
                    vec![Arc::new(FifoCheckpoint {
                        ts_us: entry.boundary_us,
                        next_fill: fill_partition_point(&prepared.fill_events, |f| {
                            f.fill_ts_us() < entry.boundary_us
                        }),
                        state: if allocation {
                            entry.strategy
                        } else {
                            entry.account
                        },
                    })]
                })
                .unwrap_or_default();
            // The query performs the replay itself. Do not eagerly replay
            // and retain another complete set of historical FIFO checkpoints.
            let built = CachedTimelineSource {
                prepared,
                checkpoints,
                symbols: old.symbols.clone(),
                strategies: old.strategies.clone(),
                report: old.report.clone(),
                end_state: old.end_state.clone(),
                next_checkpoint: None,
                replayed_fills: 0,
                retained_from_us: from,
            };
            sources.insert(source_key, Arc::new(built));
        }
        Ok(Self {
            config,
            snapshots: self.snapshots.clone(),
            strategy_snapshots: self.strategy_snapshots.clone(),
            histories: Arc::default(),
            sources,
            inputs: self.inputs.clone(),
            results: Arc::new(crate::analysis::QueryCache::new(0)),
            mark_plans: Arc::new(crate::analysis::QueryCache::new(0)),
            pending_priced: Default::default(),
            aggregate_store: self.aggregate_store.clone(),
            daily: None,
            funding_fingerprints: BTreeMap::new(),
            funding_prefixes: BTreeMap::new(),
        })
    }
}

impl NavTimelineCache {
    /// Fills of one source both received and executed at or after `start`, in
    /// receive-key order. Rows older than the resident tail come from Exec,
    /// starting at the saved cursor of the preceding day instead of loading the
    /// account's complete history.
    pub(crate) fn fills_since(
        &self,
        source: &SourceConfig,
        start: i64,
    ) -> Result<NavSourceHistory> {
        let current = self
            .histories
            .get(&source.id)
            .context("source history unavailable")?;
        let Some(boundary) = current.retained_from_us.filter(|bound| start < *bound) else {
            return Ok(current.clone());
        };
        let _budget = replay_lock();
        anyhow::ensure!(
            current.source_identity == std::fs::read(source.rocksdb_path.join("IDENTITY")).ok(),
            "Exec database changed; wait for dashboard refresh"
        );
        let cursor = match &self.daily {
            Some(store) => store
                .load(self, &source.id, start)?
                .and_then(|entry| entry.uniform_scan_from),
            None => None,
        };
        let cold = load_frozen_range(source, current, start..=boundary - 1, cursor)?;
        // The tail also retains late receipts of older fills, already in `cold`.
        let mut events = cold
            .events
            .into_iter()
            .chain(
                current
                    .events
                    .iter()
                    .filter(|e| fifo_ts_us(e) >= boundary)
                    .cloned(),
            )
            .filter(|e| e.event_ts_us >= start)
            .collect::<Vec<_>>();
        events.sort_by(|a, b| a.cmp_record_key(b));
        Ok(NavSourceHistory {
            events: events.into_iter().collect(),
            retained_from_us: Some(start),
            ..current.clone()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn same_day_keeps_shared_events_and_trims_both_clocks_on_rollover() {
        let fill = |received, executed, qty| {
            Arc::<NavEvent>::from(crate::nav::tests::event_at(
                received, executed, "BTCUSDT", 1, 1, 100., qty,
            ))
        };
        let mut history = NavSourceHistory::default();
        let mut metadata = HistoryMetadata::default();
        let mut zero = fill(10, 10, 0.);
        Arc::make_mut(&mut zero).create_ts_us = 5;
        metadata.observe(&zero);
        for i in 100..300 {
            let event = fill(i, i, 1.);
            metadata.observe(&event);
            history.events.push_back(event);
        }
        metadata.attach(&mut history);
        history.retain_since(100);
        let previous = history.clone();
        history.retain_since(100);
        assert!(history.events.ptr_eq(&previous.events));
        let mut metadata = HistoryMetadata::from_history(&history);
        let events = vec![fill(90, 80, 1.), fill(99, 310, 1.), fill(320, 95, 1.)];
        for e in &events {
            metadata.observe(e);
            history.events.push_back(e.clone());
        }
        metadata.attach(&mut history);
        history.change = Some(Arc::new(HistoryChange {
            previous_revision: 0,
            events,
            earliest_liquidity_fill_ts_us: None,
            liquidity_changes: BTreeMap::new(),
        }));
        history.retain_since(100);
        assert_eq!(history.events.len(), 202);
        assert!(history.change.is_none());
        history.retain_since(300);
        assert_eq!(history.events.len(), 2);
        assert_eq!(previous.events.len(), 200);
        assert_eq!(history.funding_symbols()["BTCUSDT"], 5);
        let reps = history.symbol_index_events().collect::<Vec<_>>();
        assert_eq!(reps.len(), 3);
        assert_eq!(reps[0].event_ts_us, 10);
        assert_eq!(fifo_ts_us(reps[1]), 80);
        assert_eq!(fifo_ts_us(reps[2]), 310);
    }

    #[test]
    fn daily_keys_are_source_scoped_ordered_and_shanghai_aligned() {
        let day = day_start(1_790_000_000_000_000);
        let first = DailyFifoStore::key("trade01", day).unwrap();
        let second = DailyFifoStore::key("trade01", day + DAY_US).unwrap();
        assert!(first < second);
        assert!(first.starts_with(&DailyFifoStore::prefix("trade01").unwrap()));
        assert!(!first.starts_with(&DailyFifoStore::prefix("trade0").unwrap()));
        assert!(DailyFifoStore::key("trade01", day + 1).is_err());
        assert!(DailyFifoStore::key("trade\0bad", day).is_err());
        assert!(DailyFifoStore::key("", day).is_err());
    }
}

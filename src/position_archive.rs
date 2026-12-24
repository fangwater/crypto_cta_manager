use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Mutex, RwLock};

pub mod codec;
pub mod cold;
pub mod migration;
pub mod online;
pub mod retention;
pub mod rewrite;
mod storage;
pub use storage::ACCOUNT_SETS_CF;
#[cfg(test)]
mod account_set_tests;
#[cfg(test)]
mod storage_tests;

use anyhow::{Context, Result, bail};
use rocksdb::{Direction, IteratorMode};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::manager_db::{self, ManagerDb, POSITION_UPDATES_CF};
use crate::strategy_catalog::PositionStrategy;
use crate::viz_snapshot::SourceFactualPositions;

const MSG_TYPE: &str = "position_update";
const SCHEMA_VERSION: u32 = 4;
/// An unchanged publication is archived at most once per this interval per
/// strategy, as a heartbeat; every change is always archived.
pub const UNCHANGED_TARGET_HEARTBEAT_US: i64 = 300_000_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchivedFactualPosition {
    pub symbol: String,
    pub qty: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usdt: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchivedSourcePositions {
    pub source_id: String,
    pub snapshot_ts_ms: i64,
    pub position_ready: bool,
    pub positions: Vec<ArchivedFactualPosition>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchivedPublishedAccount {
    pub source_id: String,
    pub binding_name: String,
    pub shares: f64,
    /// Account-specific filtered/mapped targets, including frozen shares and unit ratios.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_projection: Option<crate::target_proxy::TargetProjection>,
    /// Frozen at publication; absence in old messages is reported as a fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theoretical_fee_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub theoretical_fee_rates_by_quote: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taker_fee_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub taker_fee_rates_by_quote: BTreeMap<String, f64>,
    #[serde(default, rename = "leverage", skip_serializing_if = "Option::is_none")]
    legacy_leverage: Option<f64>,
}

impl ArchivedPublishedAccount {
    pub fn set_theoretical_fees(&mut self, fees: Option<crate::config::TheoreticalFeeRates>) {
        if let Some(fees) = fees {
            self.theoretical_fee_rate = Some(fees.default);
            self.theoretical_fee_rates_by_quote = fees.by_quote;
            self.taker_fee_rate = Some(fees.taker_default);
            self.taker_fee_rates_by_quote = fees.taker_by_quote;
        }
    }

    pub fn fee_for_symbol(&self, symbol: &str) -> Option<f64> {
        self.theoretical_fee_rates_by_quote
            .get(crate::config::symbol_quote(symbol))
            .copied()
            .or(self.theoretical_fee_rate)
    }

    pub fn effective_shares(&self) -> f64 {
        self.shares * self.legacy_leverage.unwrap_or(1.0)
    }

    pub fn taker_fee_for_symbol(&self, symbol: &str) -> Option<f64> {
        self.taker_fee_rates_by_quote
            .get(crate::config::symbol_quote(symbol))
            .copied()
            .or(self.taker_fee_rate)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PositionUpdateMsg {
    pub msg_type: String,
    pub schema_version: u32,
    pub received_at_us: i64,
    pub seq: u32,
    pub strategy: PositionStrategy,
    #[serde(default)]
    pub factual_positions: Vec<ArchivedSourcePositions>,
    #[serde(default)]
    pub published_accounts: Vec<ArchivedPublishedAccount>,
}

impl PositionUpdateMsg {
    pub fn from_strategy(
        received_at_us: i64,
        seq: u32,
        strategy: PositionStrategy,
        factual_positions: Vec<SourceFactualPositions>,
        published_accounts: Vec<ArchivedPublishedAccount>,
    ) -> Self {
        Self {
            msg_type: MSG_TYPE.to_string(),
            schema_version: SCHEMA_VERSION,
            received_at_us,
            seq,
            strategy,
            factual_positions: factual_positions.into_iter().map(archive_source).collect(),
            published_accounts,
        }
    }
}

/// Shared normalization for hot replay and durable retention checkpoints.
pub(crate) fn normalized_account_targets(
    message: &PositionUpdateMsg,
    account: &ArchivedPublishedAccount,
) -> Result<BTreeMap<String, f64>> {
    if let Some(projection) = &account.target_projection {
        let mut targets = BTreeMap::new();
        for (symbol, target) in &projection.targets {
            anyhow::ensure!(target.qty.is_finite(), "nonfinite projected target");
            let qty = crate::theoretical_nav::clean_zero(target.qty);
            if qty != 0.0 {
                targets.insert(symbol.clone(), qty);
            }
        }
        Ok(targets)
    } else {
        crate::theoretical_nav::normalized_scaled_targets(message, account.effective_shares())
    }
}

pub fn published_account(
    source_id: impl Into<String>,
    binding_name: impl Into<String>,
    shares: f64,
) -> ArchivedPublishedAccount {
    ArchivedPublishedAccount {
        source_id: source_id.into(),
        binding_name: binding_name.into(),
        shares,
        target_projection: None,
        theoretical_fee_rate: None,
        theoretical_fee_rates_by_quote: BTreeMap::new(),
        taker_fee_rate: None,
        taker_fee_rates_by_quote: BTreeMap::new(),
        legacy_leverage: None,
    }
}

fn archive_source(source: SourceFactualPositions) -> ArchivedSourcePositions {
    ArchivedSourcePositions {
        source_id: source.source_id,
        snapshot_ts_ms: source.snapshot_ts_ms,
        position_ready: source.position_ready,
        positions: source
            .positions
            .into_values()
            .map(|position| ArchivedFactualPosition {
                symbol: position.symbol,
                qty: position.qty,
                usdt: position.usdt,
            })
            .collect(),
    }
}

#[derive(Default)]
struct TargetWrites {
    revision: u64,
    retention_revision: u64,
    discarded_late_revision: u64,
    late: VecDeque<(u64, (i64, u32))>,
    // Append order, not timestamp order. Only a bounded proof that every
    // revision since an index snapshot was strictly after a curve cutoff.
    recent_timestamps: VecDeque<i64>,
}

pub struct PositionArchive {
    db: ManagerDb,
    storage: storage::Storage,
    last_key: Mutex<(i64, u32)>,
    target_writes: Mutex<TargetWrites>,
    retention: Mutex<retention::RetentionState>,
    retention_gate: RwLock<()>,
    legacy_json: bool,
    converting_json: bool,
    cold: Option<cold::manager::State>,
    // Last archived publication per strategy: content fingerprint and time.
    published: Mutex<BTreeMap<String, ([u8; 32], i64)>>,
}

/// Publication content excluding its timestamps (receipt, strategy update and
/// projection rule fetch time) and asynchronous factual observations.
pub(crate) fn publication_fingerprint(
    strategy: &PositionStrategy,
    accounts: &[ArchivedPublishedAccount],
) -> Result<[u8; 32]> {
    use sha2::Digest;
    let mut strategy = strategy.clone();
    strategy.updated_at_us = 0;
    let mut accounts = accounts.to_vec();
    for account in &mut accounts {
        if let Some(projection) = account.target_projection.as_mut() {
            projection.rules_fetched_at_us = 0;
        }
    }
    let message = PositionUpdateMsg::from_strategy(1, 0, strategy, Vec::new(), accounts);
    Ok(sha2::Sha256::digest(codec::encode_targets(&message)?).into())
}

impl PositionArchive {
    #[cfg(test)]
    pub(crate) fn hold_writes(&self, blocked: impl FnOnce()) {
        let _guard = self.last_key.lock().unwrap();
        blocked();
    }

    pub(crate) fn manager_db(&self) -> &ManagerDb {
        &self.db
    }

    pub fn open(db: ManagerDb) -> Result<Self> {
        Self::open_with_cold(db, None)
    }

    pub fn open_with_cold(
        db: ManagerDb,
        settings: Option<cold::manager::Settings>,
    ) -> Result<Self> {
        db.ensure_column_family(POSITION_UPDATES_CF)?;
        let allow_conversion = settings
            .as_ref()
            .is_some_and(|s| s.hot_conversion.is_some());
        let conversion = online::load(&db)?;
        let active_conversion = conversion.as_ref().is_some_and(|p| !p.completed);
        anyhow::ensure!(
            !active_conversion || allow_conversion,
            "unfinished hot conversion requires archive.cold.hot_conversion"
        );
        anyhow::ensure!(
            db.db().get(storage::MIGRATING_KEY)?.is_none(),
            "interrupted offline migration must be resumed explicitly"
        );
        // Validate destination/identity before enabling a format transition.
        let cold = settings
            .clone()
            .map(|s| cold::manager::State::open(&db, s))
            .transpose()?;
        let json_store = settings.is_some()
            && db.db().get(storage::FORMAT_KEY)?.is_none()
            && db.db().cf_handle(POSITION_UPDATES_CF).is_some_and(|cf| {
                db.db()
                    .iterator_cf(&cf, IteratorMode::Start)
                    .next()
                    .is_some()
            });
        let legacy_json = json_store && !allow_conversion;
        let converting_json = active_conversion || (json_store && allow_conversion);
        if json_store && allow_conversion {
            online::start(&db)?;
        } else if legacy_json {
            anyhow::ensure!(
                db.db().get(storage::MIGRATING_KEY)?.is_none(),
                "cannot cold-archive an interrupted format migration"
            );
            let cf = db.db().cf_handle(POSITION_UPDATES_CF).unwrap();
            for mode in [IteratorMode::Start, IteratorMode::End] {
                if let Some(row) = db.db().iterator_cf(&cf, mode).next() {
                    let (k, v) = row?;
                    migration::decode_json(&k, &v)?;
                }
            }
        } else if active_conversion {
            anyhow::ensure!(
                db.db().get(storage::MIGRATING_KEY)?.is_none(),
                "interrupted offline migration"
            );
            storage::families(&db)?;
        } else {
            storage::ensure_current(&db)?;
        }
        let retention = retention::RetentionState::load(&db)?;
        let last_key = latest_key(&db)?.unwrap_or((0, 0)).max(retention.head);
        if let Some(state) = &cold {
            let mut status = state.status.lock().unwrap();
            status.hot_conversion = online::load(&db)?;
            status.history_rewrite = rewrite::load(&db)?;
        }
        info!(
            path = %db.path().display(),
            cf = POSITION_UPDATES_CF,
            last_received_at_us = last_key.0,
            last_seq = last_key.1,
            "CTA Manager position update archive opened"
        );
        Ok(Self {
            db,
            storage: storage::Storage::default(),
            last_key: Mutex::new(last_key),
            target_writes: Mutex::new(TargetWrites::default()),
            retention: Mutex::new(retention),
            retention_gate: RwLock::new(()),
            legacy_json,
            converting_json,
            cold,
            published: Mutex::new(BTreeMap::new()),
        })
    }

    fn complete(&self, key: &[u8], value: &[u8]) -> Result<PositionUpdateMsg> {
        if self.legacy_json || (self.converting_json && online::is_json(value)) {
            migration::decode_json(key, value)
        } else {
            self.storage.complete(&self.db, key, value)
        }
    }

    pub fn cold_status(&self) -> Option<cold::manager::Status> {
        self.cold.as_ref().map(|s| s.status.lock().unwrap().clone())
    }

    pub fn hot_format(&self) -> &'static str {
        if self.legacy_json {
            "json"
        } else if self.converting_json
            && online::load(&self.db)
                .ok()
                .flatten()
                .is_some_and(|p| !p.completed)
        {
            "converting_json"
        } else {
            "protobuf"
        }
    }

    pub fn append(
        &self,
        received_at_us: i64,
        strategy: &PositionStrategy,
        factual_positions: Vec<SourceFactualPositions>,
        published_accounts: Vec<ArchivedPublishedAccount>,
    ) -> Result<PositionUpdateMsg> {
        self.append_inner(
            received_at_us,
            strategy,
            factual_positions,
            published_accounts,
            None,
        )
    }

    /// Keep the recoverable current target and its immutable history in one WAL write.
    pub fn append_target(
        &self,
        strategy: &PositionStrategy,
        created_at_us: i64,
        published_accounts: Vec<ArchivedPublishedAccount>,
    ) -> Result<PositionUpdateMsg> {
        self.append_inner(
            strategy.updated_at_us,
            strategy,
            Vec::new(),
            published_accounts,
            Some(created_at_us),
        )
    }

    /// Archive one accepted publication unless it repeats the strategy's last
    /// archived content within the heartbeat interval. A skipped publication
    /// writes nothing, including no factual enrichment; Exec delivery and the
    /// PostgreSQL mirror are unaffected. Returns None when skipped.
    pub fn append_publication(
        &self,
        strategy: &PositionStrategy,
        created_at_us: i64,
        published_accounts: Vec<ArchivedPublishedAccount>,
    ) -> Result<Option<PositionUpdateMsg>> {
        let fingerprint = publication_fingerprint(strategy, &published_accounts)?;
        let at = strategy.updated_at_us;
        if self
            .published
            .lock()
            .unwrap()
            .get(&strategy.strategy_name)
            .is_some_and(|(last, last_at)| {
                *last == fingerprint
                    && at >= *last_at
                    && at - *last_at < UNCHANGED_TARGET_HEARTBEAT_US
            })
        {
            // Keep restart recovery on the newest accepted version. Its content
            // equals the last synced record, so this write needs no WAL sync.
            let _writer = self.last_key.lock().unwrap();
            self.db.db().put(
                format!("position_current:{}", strategy.strategy_name),
                serde_json::to_vec(&(created_at_us, strategy))?,
            )?;
            return Ok(None);
        }
        let message = self.append_target(strategy, created_at_us, published_accounts)?;
        let mut published = self.published.lock().unwrap();
        if published
            .get(&strategy.strategy_name)
            .is_none_or(|(_, last_at)| at >= *last_at)
        {
            published.insert(strategy.strategy_name.clone(), (fingerprint, at));
        }
        Ok(Some(message))
    }

    pub fn current_target(
        &self,
        name: &str,
        created_at_us: i64,
    ) -> Result<Option<PositionStrategy>> {
        let Some(value) = self.db.db().get(format!("position_current:{name}"))? else {
            return Ok(None);
        };
        let (identity, strategy): (i64, PositionStrategy) = serde_json::from_slice(&value)?;
        anyhow::ensure!(
            strategy.strategy_name == name,
            "current target strategy identity mismatch"
        );
        strategy.validate().map_err(anyhow::Error::msg)?;
        Ok((identity == created_at_us).then_some(strategy))
    }

    /// Enrichment never changes the received target, shares, fees or target index revision.
    pub fn enrich_factual_positions(
        &self,
        message: PositionUpdateMsg,
        positions: Vec<SourceFactualPositions>,
    ) -> Result<()> {
        let _sequence = self.last_key.lock().unwrap();
        if (message.received_at_us, message.seq) < self.retention.lock().unwrap().sealed {
            return Ok(());
        }
        let handle = self
            .db
            .db()
            .cf_handle(POSITION_UPDATES_CF)
            .context("position_updates column family disappeared")?;
        let key = manager_db::encode_seq_key(message.received_at_us, message.seq)?;
        let bytes = self
            .db
            .db()
            .get_cf(&handle, key)?
            .context("enrichment target is missing")?;
        if self.legacy_json || (self.converting_json && online::is_json(&bytes)) {
            let mut target = migration::decode_json(&key, &bytes)?;
            anyhow::ensure!(
                target.strategy.strategy_name == message.strategy.strategy_name,
                "legacy enrichment identity mismatch"
            );
            target.factual_positions = positions.into_iter().map(archive_source).collect();
            if self.converting_json {
                let observed = std::mem::take(&mut target.factual_positions);
                target.factual_positions = serde_json::from_slice(&serde_json::to_vec(&observed)?)?;
                let mut batch = rocksdb::WriteBatch::default();
                let pending = self.storage.stage(&self.db, &target, &mut batch, true)?;
                match self.db.db().write(batch) {
                    Ok(()) => self.storage.published(pending),
                    Err(error) => {
                        self.storage.clear_cache();
                        return Err(error.into());
                    }
                }
                return Ok(());
            }
            self.db
                .db()
                .put_cf(&handle, key, serde_json::to_vec(&target)?)?;
            return Ok(());
        }
        let target = self.storage.decode_hot(&self.db, &bytes)?;
        anyhow::ensure!(
            target.strategy.strategy_name == message.strategy.strategy_name,
            "enrichment strategy identity mismatch"
        );
        // Retain the established JSON parsing boundary for newly observed data,
        // without reserializing or rewriting the immutable frozen target.
        let positions: Vec<_> = positions.into_iter().map(archive_source).collect();
        let positions: Vec<ArchivedSourcePositions> =
            serde_json::from_slice(&serde_json::to_vec(&positions)?)?;
        let mut batch = rocksdb::WriteBatch::default();
        let pending = self.storage.stage_positions(
            &self.db,
            key,
            &target.strategy.strategy_name,
            &positions,
            &mut batch,
        )?;
        match self.db.db().write(batch) {
            Ok(()) => self.storage.published(pending),
            Err(error) => {
                self.storage.clear_cache();
                return Err(error.into());
            }
        }
        Ok(())
    }

    fn append_inner(
        &self,
        received_at_us: i64,
        strategy: &PositionStrategy,
        factual_positions: Vec<SourceFactualPositions>,
        published_accounts: Vec<ArchivedPublishedAccount>,
        current_identity: Option<i64>,
    ) -> Result<PositionUpdateMsg> {
        if received_at_us <= 0 {
            bail!("position update received_at_us must be positive");
        }
        strategy
            .validate()
            .map_err(|error| anyhow::anyhow!(error))?;
        // Hold allocation through the write so the head never advertises an
        // uncommitted message, including concurrently completed HTTP requests.
        let mut last = self
            .last_key
            .lock()
            .expect("position archive sequence lock poisoned");
        let handle = self
            .db
            .db()
            .cf_handle(POSITION_UPDATES_CF)
            .context("position_updates column family disappeared")?;
        // A WAL sync error may be reported after its atomic batch was committed.
        // The ordered background writer retries that exact target, never a new event.
        if let Some(identity) = current_identity
            && self
                .db
                .db()
                .get(format!("position_current:{}", strategy.strategy_name))?
                .as_deref()
                == Some(serde_json::to_vec(&(identity, strategy))?.as_slice())
        {
            let start = manager_db::encode_seq_key(received_at_us, 0)?;
            for item in self
                .db
                .db()
                .iterator_cf(&handle, IteratorMode::From(&start, Direction::Forward))
            {
                let (key, value) = item?;
                let cursor =
                    manager_db::decode_seq_key(&key).context("invalid archived target key")?;
                if cursor.0 != received_at_us {
                    break;
                }
                let message = self.complete(&key, &value)?;
                if message.strategy.strategy_name == strategy.strategy_name
                    && message.strategy.updated_at_us == strategy.updated_at_us
                {
                    // Visibility alone does not prove that the failed sync was durable.
                    self.db.db().flush_wal(true)?;
                    self.record_append(&mut last, cursor)?;
                    return Ok(message);
                }
            }
            bail!("current target has no matching atomic archive event");
        }
        anyhow::ensure!(
            (received_at_us, 0) >= self.retention.lock().unwrap().sealed,
            "historical target is inside the sealed archive range"
        );
        let seq = if received_at_us > last.0 {
            0
        } else if received_at_us == last.0 {
            last.1
                .checked_add(1)
                .context("position archive sequence exhausted")?
        } else {
            let upper = manager_db::encode_seq_key(received_at_us, u32::MAX)?;
            let previous = self
                .db
                .db()
                .iterator_cf(&handle, IteratorMode::From(&upper, Direction::Reverse))
                .next();
            match previous {
                Some(Ok((key, _))) => match manager_db::decode_seq_key(&key) {
                    Some((ts, seq)) if ts == received_at_us => seq
                        .checked_add(1)
                        .context("position archive sequence exhausted")?,
                    _ => 0,
                },
                Some(Err(error)) => return Err(error).context("read historical target sequence"),
                None => 0,
            }
        };
        let msg = PositionUpdateMsg::from_strategy(
            received_at_us,
            seq,
            strategy.clone(),
            factual_positions,
            published_accounts,
        );
        // Match the historical disk JSON parser's numeric interpretation. Do not
        // change serde_json features or reparse existing binary records.
        let original_json = serde_json::to_vec(&msg)?;
        let msg: PositionUpdateMsg = serde_json::from_slice(&original_json)?;
        let mut batch = rocksdb::WriteBatch::default();
        let pending = if self.legacy_json {
            batch.put_cf(
                &handle,
                manager_db::encode_seq_key(received_at_us, seq)?,
                original_json,
            );
            None
        } else {
            Some(self.storage.stage(&self.db, &msg, &mut batch, true)?)
        };
        if let Some(identity) = current_identity {
            batch.put(
                format!("position_current:{}", strategy.strategy_name),
                serde_json::to_vec(&(identity, strategy))?,
            );
        }
        let mut options = rocksdb::WriteOptions::default();
        options.set_sync(current_identity.is_some());
        let written = self.db.db().write_opt(batch, &options).with_context(|| {
            format!(
                "failed to append position update {} seq {seq}",
                strategy.strategy_name
            )
        });
        if let Err(error) = written {
            self.storage.clear_cache();
            return Err(error);
        }
        if let Some(pending) = pending {
            self.storage.published(pending);
        }
        self.record_append(&mut last, (received_at_us, seq))?;
        Ok(msg)
    }

    fn record_append(&self, last: &mut (i64, u32), key: (i64, u32)) -> Result<()> {
        let mut writes = self.target_writes.lock().unwrap();
        writes.revision = writes
            .revision
            .checked_add(1)
            .context("target revision exhausted")?;
        if writes.recent_timestamps.len() == 2048 {
            writes.recent_timestamps.pop_front();
        }
        writes.recent_timestamps.push_back(key.0);
        if key < *last {
            let revision = writes.revision;
            writes.late.push_back((revision, key));
            if writes.late.len() > 1024 {
                writes.discarded_late_revision = writes.late.pop_front().unwrap().0;
            }
        }
        *last = (*last).max(key);
        Ok(())
    }

    pub(crate) fn targets_unchanged_through(&self, revision: u64, end: i64) -> bool {
        let writes = self.target_writes.lock().unwrap();
        // A retention revision is never an append. Reject it before counting
        // back through the consecutive suffix of append timestamps.
        if revision < writes.retention_revision || revision > writes.revision {
            return false;
        }
        let changes = writes.revision - revision;
        changes <= writes.recent_timestamps.len() as u64
            && writes
                .recent_timestamps
                .iter()
                .rev()
                .take(changes as usize)
                .all(|&ts| ts > end)
    }

    pub fn target_changes_since(
        &self,
        revision: u64,
        stable_cursor: Option<(i64, u32)>,
    ) -> (u64, bool, bool) {
        let writes = self.target_writes.lock().unwrap();
        let invalidated = stable_cursor.is_some_and(|cursor| {
            revision < writes.discarded_late_revision
                || writes
                    .late
                    .iter()
                    .any(|(change, key)| *change > revision && *key <= cursor)
        });
        (
            writes.revision,
            invalidated,
            revision < writes.retention_revision,
        )
    }

    pub fn latest(&self) -> Result<Option<PositionUpdateMsg>> {
        let _retention = self.retention_read();
        let handle = self
            .db
            .db()
            .cf_handle(POSITION_UPDATES_CF)
            .context("position_updates column family disappeared")?;
        let mut iter = self.db.db().iterator_cf(&handle, IteratorMode::End);
        match iter.next() {
            Some(Ok((key, value))) => {
                if manager_db::decode_seq_key(&key).context("invalid archive key")?
                    < self.retention_floor()
                {
                    return Ok(None);
                }
                self.complete(&key, &value).map(Some)
            }
            Some(Err(error)) => Err(error).context("failed to read latest position update"),
            None => Ok(None),
        }
    }

    pub fn scan_from(&self, start_received_at_us: i64) -> Result<Vec<PositionUpdateMsg>> {
        if start_received_at_us < 0 {
            bail!("position update scan start must not be negative");
        }
        let _retention = self.retention_read();
        let floor = self.retention_floor();
        anyhow::ensure!(
            start_received_at_us.max(1) >= floor.0,
            "requested position signals are in the offline archive"
        );
        let handle = self
            .db
            .db()
            .cf_handle(POSITION_UPDATES_CF)
            .context("position_updates column family disappeared")?;
        let start = manager_db::encode_seq_key(start_received_at_us.max(1), 0)?;
        let mut out = Vec::new();
        let iter = self
            .db
            .db()
            .iterator_cf(&handle, IteratorMode::From(&start, Direction::Forward));
        for item in iter {
            let (key, value) = item.context("failed to iterate position updates")?;
            if manager_db::decode_seq_key(&key).context("invalid archive key")? < floor {
                continue;
            }
            out.push(self.complete(&key, &value)?);
        }
        Ok(out)
    }

    /// Stream only execution inputs. Factual account snapshots can be much larger
    /// than the targets and are not inputs to the theoretical execution model.
    pub fn visit_target_updates_through(
        &self,
        end_received_at_us: i64,
        visit: impl FnMut(PositionUpdateMsg) -> Result<()>,
    ) -> Result<()> {
        self.visit_target_updates_after(None, end_received_at_us, visit)
    }

    pub fn latest_cursor(&self) -> (i64, u32) {
        *self
            .last_key
            .lock()
            .expect("position archive sequence lock poisoned")
    }

    pub fn visit_target_updates_after(
        &self,
        after: Option<(i64, u32)>,
        end_received_at_us: i64,
        visit: impl FnMut(PositionUpdateMsg) -> Result<()>,
    ) -> Result<()> {
        let retention = self.retention_read();
        self.visit_target_updates_guarded(&retention, after, end_received_at_us, visit)
    }

    // A caller reading the boundary and its suffix must hold ONE guard across
    // both. Reacquiring an RwLock reader can deadlock behind a pending writer.
    pub(crate) fn visit_target_updates_guarded(
        &self,
        _retention: &std::sync::RwLockReadGuard<'_, ()>,
        after: Option<(i64, u32)>,
        end_received_at_us: i64,
        mut visit: impl FnMut(PositionUpdateMsg) -> Result<()>,
    ) -> Result<()> {
        fn decode_batch(
            archive: &PositionArchive,
            batch: &[((i64, u32), Box<[u8]>)],
            legacy: bool,
            converting: bool,
        ) -> Result<Vec<PositionUpdateMsg>> {
            use rayon::prelude::*;
            crate::analysis::run(|| {
                batch
                    .par_iter()
                    .map(|(cursor, value)| {
                        let message = archive
                            .storage
                            .decode_target_hot(&archive.db, value, legacy, converting)
                            .context("failed to decode archived execution targets")?;
                        anyhow::ensure!(
                            (message.received_at_us, message.seq) == *cursor,
                            "archived target timestamp does not match its key"
                        );
                        anyhow::ensure!(
                            message.factual_positions.is_empty(),
                            "target record contains inline factual data"
                        );
                        Ok(message)
                    })
                    .collect()
            })
        }
        let handle = self
            .db
            .db()
            .cf_handle(POSITION_UPDATES_CF)
            .context("position_updates column family disappeared")?;
        let floor = self.retention_floor();
        let start_key = after.unwrap_or((1, 0)).max(floor);
        let start = manager_db::encode_seq_key(start_key.0, start_key.1)?;
        let mut batch = Vec::with_capacity(256);
        let mut batch_bytes = 0;
        for item in self
            .db
            .db()
            .iterator_cf(&handle, IteratorMode::From(&start, Direction::Forward))
        {
            let (key, value) = item.context("failed to iterate target updates")?;
            let cursor = manager_db::decode_seq_key(&key).context("invalid target update key")?;
            if after.is_some_and(|after| cursor <= after) {
                continue;
            }
            let (received_at_us, _) = cursor;
            if received_at_us > end_received_at_us {
                break;
            }
            batch_bytes += value.len();
            batch.push((cursor, value));
            if batch.len() >= 256 || batch_bytes >= 8 * 1024 * 1024 {
                for message in decode_batch(self, &batch, self.legacy_json, self.converting_json)? {
                    visit(message)?;
                }
                batch.clear();
                batch_bytes = 0;
            }
        }
        for message in decode_batch(self, &batch, self.legacy_json, self.converting_json)? {
            visit(message)?;
        }
        Ok(())
    }

    /// Preserve the external JSON contract while reading split binary records.
    pub fn raw_json_page(&self, after: Option<(i64, u32)>, limit: usize) -> Result<Vec<u8>> {
        self.raw_json_page_for_sources(after, limit, None, None, Default::default())
    }

    pub(crate) fn raw_json_page_for_sources(
        &self,
        after: Option<(i64, u32)>,
        limit: usize,
        allowed_source_ids: Option<&BTreeSet<String>>,
        allowed_strategy_names: Option<&BTreeSet<String>>,
        order_templates: crate::strategy_catalog::OrderTemplateAccess<'_>,
    ) -> Result<Vec<u8>> {
        let _retention = self.retention_read();
        anyhow::ensure!(
            self.retention_floor() == (1, 0)
                || after.is_none_or(|cursor| cursor >= self.retention_floor()),
            "requested position signals are in the offline archive"
        );
        if limit == 0 {
            bail!("position update page limit must be greater than zero");
        }
        if after.is_some_and(|(received_at_us, _)| received_at_us < 0) {
            bail!("position update cursor timestamp must not be negative");
        }
        let handle = self
            .db
            .db()
            .cf_handle(POSITION_UPDATES_CF)
            .context("position_updates column family disappeared")?;
        let mut output = Vec::from(&b"["[..]);
        let mut first = true;
        let start = after.unwrap_or((1, 0)).max(self.retention_floor());
        let start = manager_db::encode_seq_key(start.0.max(1), start.1)?;
        let iter = self
            .db
            .db()
            .iterator_cf(&handle, IteratorMode::From(&start, Direction::Forward));
        let mut count = 0;
        for item in iter {
            let (key, value) = item.context("failed to iterate position updates")?;
            let Some(cursor) = manager_db::decode_seq_key(&key) else {
                bail!("position update archive contains an invalid sequence key");
            };
            if after.is_some_and(|after| cursor <= after) {
                continue;
            }
            let mut message = self.complete(&key, &value)?;
            if let Some(allowed_strategy_names) = allowed_strategy_names
                && !allowed_strategy_names.contains(&message.strategy.strategy_name)
            {
                continue;
            }
            if let Some(allowed_source_ids) = allowed_source_ids {
                message
                    .published_accounts
                    .retain(|account| allowed_source_ids.contains(&account.source_id));
                message
                    .factual_positions
                    .retain(|source| allowed_source_ids.contains(&source.source_id));
                if message.published_accounts.is_empty() && message.factual_positions.is_empty() {
                    continue;
                }
            }
            order_templates.filter_overrides(&mut message.strategy.symbol_order_strategy_overrides);
            let value = serde_json::to_vec(&message)
                .context("failed to encode filtered position update")?;
            if !first {
                output.push(b',');
            }
            output.extend_from_slice(&value);
            first = false;
            count += 1;
            if count == limit {
                break;
            }
        }
        output.push(b']');
        Ok(output)
    }
}

fn decode_msg(bytes: &[u8]) -> Result<PositionUpdateMsg> {
    codec::decode(bytes)
}

fn latest_key(db: &ManagerDb) -> Result<Option<(i64, u32)>> {
    let Some(handle) = db.db().cf_handle(POSITION_UPDATES_CF) else {
        return Ok(None);
    };
    let mut iter = db.db().iterator_cf(&handle, IteratorMode::End);
    match iter.next() {
        Some(Ok((key, _))) => {
            let Some(decoded) = manager_db::decode_seq_key(&key) else {
                warn!("ignoring unreadable latest position update key");
                return Ok(None);
            };
            Ok(Some(decoded))
        }
        Some(Err(error)) => Err(error).context("failed to inspect latest position update key"),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tempfile::TempDir;

    #[test]
    fn target_cutoff_requires_all_new_appends_and_rejects_retirement() {
        let dir = TempDir::new().unwrap();
        let archive = PositionArchive::open(ManagerDb::open(dir.path()).unwrap()).unwrap();
        let mut last = (0, 0);
        assert!(archive.targets_unchanged_through(0, 100));
        archive.record_append(&mut last, (105, 0)).unwrap();
        archive.record_append(&mut last, (102, 0)).unwrap();
        assert!(archive.targets_unchanged_through(0, 101));
        assert!(!archive.targets_unchanged_through(0, 102));
        archive.record_append(&mut last, (100, 0)).unwrap();
        assert!(!archive.targets_unchanged_through(2, 100));
        for i in 0..2048 {
            archive.record_append(&mut last, (200 + i, 0)).unwrap();
        }
        assert!(!archive.targets_unchanged_through(2, 90));
        assert!(archive.targets_unchanged_through(3, 100));
        let before = {
            let mut writes = archive.target_writes.lock().unwrap();
            let before = writes.revision;
            writes.revision += 1;
            writes.retention_revision = writes.revision;
            before
        };
        assert!(!archive.targets_unchanged_through(before, 90));
        archive.record_append(&mut last, (9999, 0)).unwrap();
        assert!(archive.targets_unchanged_through(before + 1, 90));
        assert!(!archive.targets_unchanged_through(before + 3, 90));
    }

    #[test]
    fn durable_current_target_survives_reopen_without_configuration_events_rewinding_it() {
        let dir = TempDir::new().unwrap();
        {
            let archive = PositionArchive::open(ManagerDb::open(dir.path()).unwrap()).unwrap();
            let first = strategy("live", 1.0, 0, 100);
            let latest = strategy("live", 2.0, 1, 200);
            archive.append_target(&first, 7, vec![]).unwrap();
            archive.append_target(&latest, 7, vec![]).unwrap();
            archive.append(300, &first, vec![], vec![]).unwrap();
        }
        let archive = PositionArchive::open(ManagerDb::open(dir.path()).unwrap()).unwrap();
        let latest = archive.current_target("live", 7).unwrap().unwrap();
        assert_eq!(latest.targets["BTCUSDT"].qty, 2.0);
        assert_eq!(latest.targets["BTCUSDT"].signal, 1);
        assert!(archive.current_target("live", 8).unwrap().is_none());
        assert_eq!(archive.scan_from(0).unwrap().len(), 3);
    }

    #[test]
    fn retrying_committed_target_does_not_duplicate_history_or_rewind_head() {
        let dir = TempDir::new().unwrap();
        let archive = PositionArchive::open(ManagerDb::open(dir.path()).unwrap()).unwrap();
        let target = strategy("live", 2.0, 1, 200);
        let first = archive.append_target(&target, 7, vec![]).unwrap();
        archive.append(300, &target, vec![], vec![]).unwrap();
        assert_eq!(archive.append_target(&target, 7, vec![]).unwrap(), first);
        assert_eq!(archive.latest_cursor(), (300, 0));
        assert_eq!(archive.scan_from(0).unwrap().len(), 2);
        let fractional = strategy("fractional", 4.768371585604782e-8, 0, 400);
        let recorded = archive.append_target(&fractional, 8, vec![]).unwrap();
        let retried = archive.append_target(&fractional, 8, vec![]).unwrap();
        assert_eq!(
            (retried.received_at_us, retried.seq),
            (recorded.received_at_us, recorded.seq)
        );
        assert_eq!(archive.scan_from(0).unwrap().len(), 3);
    }

    use super::*;
    use crate::order_config::TargetPosition;

    fn strategy(name: &str, qty: f64, signal: i32, updated_at_us: i64) -> PositionStrategy {
        PositionStrategy {
            strategy_name: name.to_string(),
            targets: BTreeMap::from([(
                "BTCUSDT".to_string(),
                TargetPosition {
                    clear: false,
                    qty,
                    signal,
                },
            )]),
            symbol_order_strategy_overrides: BTreeMap::new(),
            paced_twap_minutes: None,
            updated_at_us,
        }
    }

    #[test]
    fn clear_remains_explicit_in_durable_archive_and_has_zero_theoretical_quantity() {
        let dir = TempDir::new().unwrap();
        let archive = PositionArchive::open(ManagerDb::open(dir.path()).unwrap()).unwrap();
        let mut strategy = strategy("cta_recovered", 0.0, 0, 11);
        strategy.targets.insert(
            "BTCUSDT".into(),
            serde_json::from_value(serde_json::json!({"qty":"clear","signal":0})).unwrap(),
        );
        archive
            .append(
                1_700_000_000_000_001,
                &strategy,
                Vec::new(),
                vec![published_account("fixture", "cta_recovered", 3.0)],
            )
            .unwrap();
        drop(archive);
        let archive = PositionArchive::open(ManagerDb::open(dir.path()).unwrap()).unwrap();
        let record = archive.latest().unwrap().unwrap();
        assert!(record.strategy.targets["BTCUSDT"].clear);
        assert_eq!(record.strategy.targets["BTCUSDT"].qty, 0.0);
        assert_eq!(
            serde_json::to_value(&record).unwrap()["strategy"]["targets"]["BTCUSDT"]["qty"],
            "clear"
        );
        assert_eq!(record.published_accounts[0].effective_shares(), 3.0);
    }

    #[test]
    fn appends_one_message_per_accepted_position_update() {
        let dir = TempDir::new().unwrap();
        let archive = PositionArchive::open(ManagerDb::open(dir.path()).unwrap()).unwrap();
        let first = archive
            .append(
                1_700_000_000_000_001,
                &strategy("cta_a", 0.1, 1, 11),
                Vec::new(),
                Vec::new(),
            )
            .unwrap();
        let second = archive
            .append(
                1_700_000_000_000_001,
                &strategy("cta_a", 0.2, -1, 12),
                vec![SourceFactualPositions {
                    source_id: "binance_exec_trade01".into(),
                    snapshot_ts_ms: 1_700_000_000_000,
                    position_ready: true,
                    positions: BTreeMap::from([(
                        "BTCUSDT".into(),
                        crate::viz_snapshot::FactualPosition {
                            symbol: "BTCUSDT".into(),
                            qty: 0.15,
                            usdt: Some(1_500.0),
                        },
                    )]),
                }],
                vec![published_account("binance_exec_trade01", "cta_a", 2.0)],
            )
            .unwrap();

        assert_eq!(first.msg_type, "position_update");
        assert_eq!(first.schema_version, 4);
        assert_eq!(first.seq, 0);
        assert!(first.factual_positions.is_empty());
        assert!(first.published_accounts.is_empty());
        assert_eq!(second.factual_positions.len(), 1);
        assert_eq!(second.published_accounts.len(), 1);
        assert_eq!(
            second.published_accounts[0].source_id,
            "binance_exec_trade01"
        );
        assert!((second.published_accounts[0].shares - 2.0).abs() < 1e-12);
        assert!((second.published_accounts[0].effective_shares() - 2.0).abs() < 1e-12);
        assert_eq!(
            second.factual_positions[0].source_id,
            "binance_exec_trade01"
        );
        assert!((second.factual_positions[0].positions[0].qty - 0.15).abs() < 1e-12);
        assert_eq!(second.seq, 1);
        assert!((second.strategy.targets["BTCUSDT"].qty - 0.2).abs() < 1e-12);
        assert_eq!(second.strategy.targets["BTCUSDT"].signal, -1);
        let encoded = serde_json::to_value(&second).unwrap();
        assert!(encoded["strategy"].get("equity_usdt").is_none());
        assert!(encoded["published_accounts"][0].get("leverage").is_none());

        let latest = archive.latest().unwrap().expect("latest");
        assert_eq!(latest, second);
        let scanned = archive.scan_from(1_700_000_000_000_001).unwrap();
        assert_eq!(scanned, vec![first, second]);
    }

    #[test]
    fn target_stream_preserves_execution_inputs_and_skips_snapshots_and_future_messages() {
        use prost::Message;
        let dir = TempDir::new().unwrap();
        let db = ManagerDb::open(dir.path()).unwrap();
        let archive = PositionArchive::open(db.clone()).unwrap();
        let mut account = published_account("binance_exec_trade01", "cta_a", 2.0);
        account.legacy_leverage = Some(3.0);
        account.theoretical_fee_rate = Some(-0.0001);
        let first = archive
            .append(
                100,
                &strategy("cta_a", 0.2, -1, 12),
                Vec::new(),
                vec![account],
            )
            .unwrap();
        // Theory never reads the separate observation payload, even if that
        // diagnostic data is corrupt. The stored target stays untouched.
        let handle = db.db().cf_handle(POSITION_UPDATES_CF).unwrap();
        let stored = db
            .db()
            .get_cf(&handle, manager_db::encode_seq_key(100, 0).unwrap())
            .unwrap()
            .unwrap();
        // Hot accounts are a day-local AccountSet reference, never inline.
        assert!(
            !codec::pb::Record::decode(stored.as_slice())
                .unwrap()
                .account_set
                .is_empty()
        );
        let observations = db.db().cf_handle(storage::OBSERVATIONS_CF).unwrap();
        db.db()
            .put_cf(
                &observations,
                manager_db::encode_seq_key(100, 0).unwrap(),
                b"corrupt observation payload",
            )
            .unwrap();
        // The end bound must stop before decoding any later record.
        db.db()
            .put_cf(
                &handle,
                manager_db::encode_seq_key(101, 0).unwrap(),
                b"invalid Protobuf",
            )
            .unwrap();
        let mut read = Vec::new();
        archive
            .visit_target_updates_through(100, |message| {
                read.push(message);
                Ok(())
            })
            .unwrap();
        assert_eq!(read, vec![first]);
        assert_eq!(read[0].published_accounts[0].effective_shares(), 6.0);
        assert!(
            archive
                .visit_target_updates_through(101, |_| Ok(()))
                .is_err()
        );
        assert_eq!(
            db.db()
                .get_cf(&handle, manager_db::encode_seq_key(100, 0).unwrap())
                .unwrap()
                .unwrap(),
            stored
        );
    }

    #[test]
    fn raw_json_page_keeps_stored_messages_unmodified_and_pages_by_sequence() {
        let dir = TempDir::new().unwrap();
        let archive = PositionArchive::open(ManagerDb::open(dir.path()).unwrap()).unwrap();
        let first = archive
            .append(
                1_700_000_000_000_001,
                &strategy("cta_a", 0.1, 1, 11),
                Vec::new(),
                Vec::new(),
            )
            .unwrap();
        let second = archive
            .append(
                1_700_000_000_000_001,
                &strategy("cta_b", -0.2, 0, 12),
                Vec::new(),
                Vec::new(),
            )
            .unwrap();

        let first_json = String::from_utf8(serde_json::to_vec(&first).unwrap()).unwrap();
        let second_json = String::from_utf8(serde_json::to_vec(&second).unwrap()).unwrap();
        assert_eq!(
            archive.raw_json_page(None, 1).unwrap(),
            format!("[{first_json}]").as_bytes()
        );
        assert_eq!(
            archive
                .raw_json_page(Some((first.received_at_us, first.seq)), 1)
                .unwrap(),
            format!("[{second_json}]").as_bytes()
        );
        assert_eq!(
            archive
                .raw_json_page(Some((second.received_at_us, second.seq)), 100)
                .unwrap(),
            b"[]"
        );
    }

    #[test]
    fn continues_sequence_after_reopen() {
        let dir = TempDir::new().unwrap();
        {
            let archive = PositionArchive::open(ManagerDb::open(dir.path()).unwrap()).unwrap();
            archive
                .append(
                    1_700_000_000_000_001,
                    &strategy("cta_a", 0.1, 0, 11),
                    Vec::new(),
                    Vec::new(),
                )
                .unwrap();
        }
        let archive = PositionArchive::open(ManagerDb::open(dir.path()).unwrap()).unwrap();
        let same_tick = archive
            .append(
                1_700_000_000_000_001,
                &strategy("cta_a", 0.2, 1, 12),
                Vec::new(),
                Vec::new(),
            )
            .unwrap();
        let later = archive
            .append(
                1_700_000_000_000_002,
                &strategy("cta_a", 0.3, 2, 13),
                Vec::new(),
                Vec::new(),
            )
            .unwrap();
        assert_eq!(same_tick.seq, 1);
        assert_eq!(later.seq, 0);
    }

    #[test]
    fn reads_legacy_messages_without_published_accounts() {
        let raw = serde_json::json!({
            "msg_type": "position_update",
            "schema_version": 2,
            "received_at_us": 1,
            "seq": 0,
            "strategy": {
                "strategy_name": "cta_a",
                "equity_usdt": 10000.0,
                "targets": {"BTCUSDT": {"qty": 0.1, "signal": 0}},
                "updated_at_us": 1
            },
            "factual_positions": []
        });
        let msg: PositionUpdateMsg = serde_json::from_value(raw).unwrap();
        assert!(msg.published_accounts.is_empty());
        assert_eq!(msg.schema_version, 2);
    }

    #[test]
    fn folds_legacy_leverage_into_effective_historical_shares() {
        let raw = serde_json::json!({
            "source_id": "binance_exec_trade01",
            "binding_name": "cta_a",
            "shares": 2.0,
            "leverage": 3.0
        });
        let account: ArchivedPublishedAccount = serde_json::from_value(raw).unwrap();
        assert!((account.effective_shares() - 6.0).abs() < 1e-12);
    }

    #[test]
    fn parallel_target_batches_preserve_order_and_resume_within_same_timestamp() {
        let dir = TempDir::new().unwrap();
        let archive = PositionArchive::open(ManagerDb::open(dir.path()).unwrap()).unwrap();
        for index in 0..600 {
            archive
                .append(
                    100 + index / 3,
                    &strategy("cta_a", index as f64, 0, index),
                    Vec::new(),
                    vec![published_account("binance_exec_trade01", "cta_a", 2.0)],
                )
                .unwrap();
        }
        let mut seen = Vec::new();
        archive
            .visit_target_updates_after(Some((133, 1)), 280, |message| {
                assert!(message.factual_positions.is_empty());
                seen.push((
                    message.received_at_us,
                    message.seq,
                    message.strategy.targets["BTCUSDT"].qty,
                ));
                Ok(())
            })
            .unwrap();
        let expected = (0..600)
            .filter_map(|index| {
                let cursor = (100 + index / 3, (index % 3) as u32);
                (cursor > (133, 1) && cursor.0 <= 280).then_some((cursor.0, cursor.1, index as f64))
            })
            .collect::<Vec<_>>();
        assert_eq!(seen, expected);
        assert!(seen.len() > 256);
    }
}

//! Explicit, resumable rewrite of retained hot signal history (operator
//! instruction 2026-12-21). It removes unchanged publications that repeat the
//! strategy's last kept record within the heartbeat interval, converts inline
//! accounts to day-local account sets, and compacts each finished Shanghai day.
//!
//! Every removed record is first appended to a durable restore manifest: the
//! fields that differ from its kept record (key, strategy update time and
//! projection fetch times) plus its raw factual observation references. A
//! record is removed only after reconstructing it from the kept record
//! reproduces its typed target encoding bit for bit. `restore` re-inserts the
//! removed records offline while their kept records are still retained.
use super::*;
use anyhow::ensure;
use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use prost::Message;
use std::io::{BufRead, BufReader, Seek};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

pub const META: &[u8] = b"position_history_rewrite";
/// Records newer than this are left to live publication and enrichment.
const SETTLED_US: i64 = 3_600_000_000;
const SHANGHAI_OFFSET_US: i64 = 8 * 3_600_000_000;

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Directory for the restore manifest, outside the RocksDB directory.
    pub manifest_dir: PathBuf,
    pub max_records: usize,
    pub max_bytes: usize,
    pub max_work_millis: u64,
    pub pause_millis: u64,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            manifest_dir: PathBuf::new(),
            max_records: 2000,
            max_bytes: 16 * 1024 * 1024,
            max_work_millis: 200,
            pause_millis: 200,
        }
    }
}
impl Settings {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.manifest_dir.is_absolute()
                && self
                    .manifest_dir
                    .components()
                    .all(|c| matches!(c, Component::RootDir | Component::Normal(_))),
            "history_rewrite.manifest_dir must be an absolute path without parent components"
        );
        ensure!(
            (1..=100_000).contains(&self.max_records)
                && (64 * 1024..=256 * 1024 * 1024).contains(&self.max_bytes)
                && (1..=10_000).contains(&self.max_work_millis)
                && self.pause_millis <= 60_000,
            "invalid history rewrite limits"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Kept {
    pub fingerprint: String,
    pub key: (i64, u32),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Progress {
    pub identity: String,
    pub original_head: (i64, u32),
    pub cursor: Option<(i64, u32)>,
    pub scanned_records: u64,
    pub removed_records: u64,
    pub converted_records: u64,
    pub manifest: PathBuf,
    pub manifest_bytes: u64,
    /// Every key below this has been rewritten and compacted.
    pub compacted_before: (i64, u32),
    pub completed: bool,
    pub kept: BTreeMap<String, Kept>,
}

/// One removed record: everything that differs from its kept record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Removed {
    pub key: (i64, u32),
    pub kept: (i64, u32),
    pub updated_at_us: i64,
    pub fetched_at_us: Vec<Option<i64>>,
    pub observations: Option<Vec<u8>>,
}

pub(super) fn load(db: &ManagerDb) -> Result<Option<Progress>> {
    let Some(bytes) = db.db().get(META)? else {
        return Ok(None);
    };
    let progress: Progress = serde_json::from_slice(&bytes)?;
    ensure!(
        progress.identity == std::fs::read_to_string(db.path().join("IDENTITY"))?.trim(),
        "history rewrite belongs to another Manager store"
    );
    Ok(Some(progress))
}

/// Whether an unfinished rewrite owns the oldest hot prefix.
pub(super) fn active(db: &ManagerDb) -> Result<bool> {
    Ok(load(db)?.is_some_and(|p| !p.completed))
}

fn sync() -> rocksdb::WriteOptions {
    let mut options = rocksdb::WriteOptions::default();
    options.set_sync(true);
    options
}

fn day_start(received_at_us: i64) -> i64 {
    (received_at_us + SHANGHAI_OFFSET_US).div_euclid(storage::DAY_US) * storage::DAY_US
        - SHANGHAI_OFFSET_US
}

fn fetched_at(message: &PositionUpdateMsg) -> Vec<Option<i64>> {
    message
        .published_accounts
        .iter()
        .map(|a| a.target_projection.as_ref().map(|p| p.rules_fetched_at_us))
        .collect()
}

/// Rebuild a removed record's typed target from its kept record.
fn reconstruct(kept: &PositionUpdateMsg, removed: &Removed) -> Result<PositionUpdateMsg> {
    let mut message = kept.clone();
    message.received_at_us = removed.key.0;
    message.seq = removed.key.1;
    message.strategy.updated_at_us = removed.updated_at_us;
    message.factual_positions.clear();
    ensure!(
        message.published_accounts.len() == removed.fetched_at_us.len(),
        "removed record account count differs from its kept record"
    );
    for (account, fetched) in message
        .published_accounts
        .iter_mut()
        .zip(&removed.fetched_at_us)
    {
        match (account.target_projection.as_mut(), fetched) {
            (Some(projection), Some(at)) => projection.rules_fetched_at_us = *at,
            (None, None) => {}
            _ => anyhow::bail!("removed record projection differs from its kept record"),
        }
    }
    Ok(message)
}

fn append_manifest(path: &Path, expected_len: u64, removed: &[Removed]) -> Result<u64> {
    let mut file = std::fs::OpenOptions::new().write(true).open(path)?;
    // Discard entries of a batch that was never committed.
    let len = file.metadata()?.len();
    ensure!(
        len >= expected_len,
        "history rewrite manifest is shorter than its checkpoint"
    );
    if len > expected_len {
        file.set_len(expected_len)?;
    }
    file.seek(std::io::SeekFrom::Start(expected_len))?;
    if !removed.is_empty() {
        let mut gzip = GzEncoder::new(&mut file, Compression::default());
        rmp_serde::encode::write(&mut gzip, &removed)?;
        gzip.finish()?;
    }
    file.sync_all()?;
    Ok(file.metadata()?.len())
}

/// Read every removed-record batch from a manifest.
pub fn read_manifest(path: &Path) -> Result<Vec<Removed>> {
    let mut reader = BufReader::new(MultiGzDecoder::new(std::fs::File::open(path)?));
    let mut out = Vec::new();
    while !reader.fill_buf()?.is_empty() {
        let batch: Vec<Removed> = rmp_serde::decode::from_read(&mut reader)?;
        out.extend(batch);
    }
    Ok(out)
}

impl PositionArchive {
    pub fn history_rewrite_status(&self) -> Result<Option<Progress>> {
        load(&self.db)
    }

    fn rewrite_settings(&self) -> Option<&Settings> {
        self.cold
            .as_ref()
            .and_then(|c| c.settings.history_rewrite.as_ref())
    }

    /// Create the durable marker and an empty manifest. Idempotent.
    pub(super) fn start_history_rewrite(&self, now: i64) -> Result<Option<Progress>> {
        let Some(settings) = self.rewrite_settings() else {
            return Ok(None);
        };
        if let Some(progress) = load(&self.db)? {
            return Ok(Some(progress));
        }
        ensure!(
            !self.legacy_json
                && online::load(&self.db)?.is_none_or(|p| p.completed)
                && self.db.db().get(storage::FORMAT_KEY)?.as_deref() == Some(storage::FORMAT),
            "history rewrite requires the completed Protobuf hot store"
        );
        let Some(head) = latest_key(&self.db)? else {
            return Ok(None);
        };
        let identity = std::fs::read_to_string(self.db.path().join("IDENTITY"))?
            .trim()
            .to_string();
        std::fs::create_dir_all(&settings.manifest_dir)?;
        let manifest = settings
            .manifest_dir
            .join(format!("history-rewrite-{identity}-{now}.rmp.gz"));
        ensure!(
            !manifest.starts_with(self.db.path()),
            "history rewrite manifest must be outside the Manager RocksDB"
        );
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&manifest)?
            .sync_all()?;
        cold::sync_dir(&settings.manifest_dir)?;
        let progress = Progress {
            identity,
            original_head: head,
            cursor: None,
            scanned_records: 0,
            removed_records: 0,
            converted_records: 0,
            manifest,
            manifest_bytes: 0,
            compacted_before: self.retention_floor(),
            completed: false,
            kept: BTreeMap::new(),
        };
        self.db
            .db()
            .put_opt(META, serde_json::to_vec(&progress)?, &sync())?;
        info!(
            original_head = ?progress.original_head,
            manifest = %progress.manifest.display(),
            "history rewrite started"
        );
        Ok(Some(progress))
    }

    /// One bounded atomic batch: remove repeats, convert inline accounts.
    pub fn rewrite_history_once(&self, now: i64) -> Result<Option<Progress>> {
        let Some(settings) = self.rewrite_settings().cloned() else {
            return Ok(None);
        };
        let Some(mut progress) = self.start_history_rewrite(now)?.filter(|p| !p.completed) else {
            return Ok(None);
        };
        if let Some(cold) = &self.cold {
            cold::space::require(
                self.db.path(),
                cold.settings.min_free_bytes,
                (settings.max_bytes as u64).saturating_mul(4),
            )?;
        }
        // Never wait behind an interactive scan or the normal archive writer.
        let Ok(_readers) = self.retention_gate.try_write() else {
            return Ok(None);
        };
        let Ok(_writer) = self.last_key.try_lock() else {
            return Ok(None);
        };
        let started = Instant::now();
        let bound = progress
            .original_head
            .min((now.saturating_sub(SETTLED_US), u32::MAX));
        let from = progress
            .cursor
            .map_or((1, 0), |c| c)
            .max(self.retention_floor());
        let targets = self
            .db
            .db()
            .cf_handle(POSITION_UPDATES_CF)
            .context("missing target CF")?;
        let observations = self
            .db
            .db()
            .cf_handle(storage::OBSERVATIONS_CF)
            .context("missing observation CF")?;
        let mut read = rocksdb::ReadOptions::default();
        read.fill_cache(false);
        let mut batch = rocksdb::WriteBatch::default();
        let mut pending = storage::Pending::default();
        let mut removed = Vec::new();
        let mut kept_messages = BTreeMap::<String, PositionUpdateMsg>::new();
        let mut scanned = 0usize;
        let mut converted = 0usize;
        let mut reached_end = true;
        let mut cursor = progress.cursor;
        for row in self.db.db().iterator_cf_opt(
            &targets,
            read,
            IteratorMode::From(
                &manager_db::encode_seq_key(from.0, from.1)?,
                Direction::Forward,
            ),
        ) {
            let (key, value) = row?;
            let at = manager_db::decode_seq_key(&key).context("invalid rewrite key")?;
            if progress.cursor.is_some_and(|old| at <= old) {
                continue;
            }
            if at > bound {
                // Records after the start head are deduplicated on append.
                reached_end = bound >= progress.original_head;
                break;
            }
            if scanned >= settings.max_records
                || batch.size_in_bytes() >= settings.max_bytes
                || (scanned > 0
                    && started.elapsed().as_millis() >= u128::from(settings.max_work_millis))
            {
                reached_end = false;
                break;
            }
            scanned += 1;
            cursor = Some(at);
            let message = self.storage.decode_hot(&self.db, &value)?;
            ensure!(
                (message.received_at_us, message.seq) == at,
                "history rewrite key/message mismatch"
            );
            let name = message.strategy.strategy_name.clone();
            let fingerprint = hex::encode(publication_fingerprint(
                &message.strategy,
                &message.published_accounts,
            )?);
            let repeat = progress.kept.get(&name).filter(|k| {
                k.fingerprint == fingerprint
                    && at.0 >= k.key.0
                    && at.0 - k.key.0 < UNCHANGED_TARGET_HEARTBEAT_US
            });
            if let Some(kept) = repeat {
                let kept_message = match kept_messages.get(&name) {
                    Some(m) => m.clone(),
                    None => {
                        let k = manager_db::encode_seq_key(kept.key.0, kept.key.1)?;
                        let bytes = self
                            .db
                            .db()
                            .get_cf(&targets, k)?
                            .context("kept history record is missing")?;
                        self.storage.decode_hot(&self.db, &bytes)?
                    }
                };
                let entry = Removed {
                    key: at,
                    kept: kept.key,
                    updated_at_us: message.strategy.updated_at_us,
                    fetched_at_us: fetched_at(&message),
                    observations: self.db.db().get_cf(&observations, &key)?,
                };
                // Remove only what the manifest reproduces bit for bit.
                if reconstruct(&kept_message, &entry)
                    .and_then(|r| codec::encode_targets(&r))
                    .is_ok_and(|bytes| bytes == codec::encode_targets(&message).unwrap_or_default())
                {
                    batch.delete_cf(&targets, &key);
                    batch.delete_cf(&observations, &key);
                    removed.push(entry);
                    kept_messages.insert(name, kept_message);
                    continue;
                }
            }
            progress.kept.insert(
                name.clone(),
                Kept {
                    fingerprint,
                    key: at,
                },
            );
            kept_messages.insert(name, message.clone());
            let record = codec::pb::Record::decode(value.as_ref())?;
            if record.account_set.is_empty() && !record.accounts.is_empty() {
                let mut staged = rocksdb::WriteBatch::default();
                self.storage
                    .stage_target(&self.db, &message, &mut staged, &mut pending)?;
                let mut operations = Collect::default();
                staged.iterate_cf(&mut operations);
                // An unchanged inline fallback needs no rewrite.
                if operations.target.as_deref() != Some(value.as_ref()) {
                    staged.iterate_cf(&mut Replay(&mut batch, &self.db));
                    converted += 1;
                }
            }
        }
        if scanned == 0 && !reached_end {
            // Waiting for records to settle; no checkpoint write while idle.
            return Ok(None);
        }
        // Read the manifest's committed length from the durable checkpoint.
        progress.manifest_bytes =
            append_manifest(&progress.manifest, progress.manifest_bytes, &removed)?;
        progress.cursor = cursor;
        progress.scanned_records += scanned as u64;
        progress.removed_records += removed.len() as u64;
        progress.converted_records += converted as u64;
        progress.completed = reached_end;
        batch.put(META, serde_json::to_vec(&progress)?);
        let result = self.db.db().write_opt(batch, &sync());
        if result.is_ok() {
            self.storage.published(pending);
        } else {
            self.storage.clear_cache();
        }
        result?;
        // Deletes and rewrites do not change any logical target or delta.
        Ok(Some(progress))
    }

    /// Compact every finished Shanghai day (all days once completed).
    pub fn compact_rewritten_history(&self) -> Result<Option<Progress>> {
        let Some(mut progress) = load(&self.db)? else {
            return Ok(None);
        };
        let Some(cursor) = progress.cursor else {
            return Ok(Some(progress));
        };
        let end = if progress.completed {
            (cursor.0.saturating_add(1), 0)
        } else {
            (day_start(cursor.0), 0)
        };
        let start = progress.compacted_before;
        if end <= start {
            return Ok(Some(progress));
        }
        let mut options = rocksdb::CompactOptions::default();
        options.set_exclusive_manual_compaction(false);
        options.set_bottommost_level_compaction(rocksdb::BottommostLevelCompaction::ForceOptimized);
        for name in [POSITION_UPDATES_CF, storage::OBSERVATIONS_CF] {
            let cf = self.db.db().cf_handle(name).context("missing signal CF")?;
            self.db.db().compact_range_cf_opt(
                &cf,
                Some(manager_db::encode_seq_key(start.0, start.1)?),
                Some(manager_db::encode_seq_key(end.0, end.1)?),
                &options,
            );
        }
        // The batch writer serializes META updates; reread before replacing.
        let _writer = self.last_key.lock().unwrap();
        let mut latest = load(&self.db)?.context("history rewrite marker disappeared")?;
        latest.compacted_before = latest.compacted_before.max(end);
        self.db
            .db()
            .put_opt(META, serde_json::to_vec(&latest)?, &sync())?;
        progress = latest;
        info!(
            compacted_before = ?progress.compacted_before,
            removed_records = progress.removed_records,
            converted_records = progress.converted_records,
            completed = progress.completed,
            "history rewrite compacted finished days"
        );
        Ok(Some(progress))
    }
}

/// Captures the staged target value of a single-record batch.
#[derive(Default)]
struct Collect {
    target: Option<Vec<u8>>,
}
impl rocksdb::WriteBatchIteratorCf for Collect {
    fn put_cf(&mut self, _: u32, key: &[u8], value: &[u8]) {
        if key.len() == 12 {
            self.target = Some(value.to_vec());
        }
    }
    fn delete_cf(&mut self, _: u32, _: &[u8]) {}
    fn merge_cf(&mut self, _: u32, _: &[u8], _: &[u8]) {}
}

/// Copies staged puts into the outer batch, mapping CF IDs back to handles.
struct Replay<'a>(&'a mut rocksdb::WriteBatch, &'a ManagerDb);
impl rocksdb::WriteBatchIteratorCf for Replay<'_> {
    fn put_cf(&mut self, _: u32, key: &[u8], value: &[u8]) {
        // Targets use 12-byte seq keys; account sets use 40-byte day keys.
        let name = if key.len() == 12 {
            POSITION_UPDATES_CF
        } else {
            storage::ACCOUNT_SETS_CF
        };
        let cf = self.1.db().cf_handle(name).expect("rewrite CF");
        self.0.put_cf(&cf, key, value);
    }
    fn delete_cf(&mut self, _: u32, _: &[u8]) {}
    fn merge_cf(&mut self, _: u32, _: &[u8], _: &[u8]) {}
}

/// Run the rewrite on a dedicated low-priority thread until it completes.
pub fn spawn(
    archive: std::sync::Arc<PositionArchive>,
    backlog: impl Fn() -> (usize, bool) + Send + 'static,
) {
    let Some(settings) = archive.rewrite_settings().cloned() else {
        return;
    };
    if load(&archive.db)
        .ok()
        .flatten()
        .is_some_and(|p| p.completed)
    {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("history-rewrite".into())
        .spawn(move || {
            cold::manager::lower_priority();
            let pause = Duration::from_millis(settings.pause_millis);
            let mut failures = 0u32;
            loop {
                let (pending, failed) = backlog();
                if pending > 0 || failed {
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
                match archive.rewrite_history_once(crate::kline::now_us()) {
                    Ok(Some(progress)) => {
                        failures = 0;
                        if let Some(cold) = &archive.cold {
                            cold.status.lock().unwrap().history_rewrite = Some(progress.clone());
                        }
                        if progress.completed
                            || progress
                                .cursor
                                .is_some_and(|c| day_start(c.0) > progress.compacted_before.0)
                        {
                            if let Err(error) = archive.compact_rewritten_history() {
                                tracing::warn!(%error, "history rewrite compaction failed");
                            }
                        }
                        if progress.completed {
                            info!(
                                removed_records = progress.removed_records,
                                converted_records = progress.converted_records,
                                manifest = %progress.manifest.display(),
                                "history rewrite completed"
                            );
                            return;
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        failures += 1;
                        tracing::warn!(%error, failures, "history rewrite batch failed; originals retained");
                        std::thread::sleep(Duration::from_secs(60.min(5 * failures as u64)));
                    }
                }
                std::thread::sleep(pause);
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "history rewrite thread creation failed");
    }
}

#[derive(Debug, Default, Serialize)]
pub struct RestoreReport {
    pub restored: u64,
    pub already_present: u64,
    pub kept_missing: u64,
}

/// Offline restore of removed records (cta_web must be stopped). Idempotent.
pub fn restore(db: ManagerDb, manifest: &Path) -> Result<RestoreReport> {
    let archive = PositionArchive::open(db)?;
    let targets = archive
        .db
        .db()
        .cf_handle(POSITION_UPDATES_CF)
        .context("missing target CF")?;
    let observations = archive
        .db
        .db()
        .cf_handle(storage::OBSERVATIONS_CF)
        .context("missing observation CF")?;
    let mut report = RestoreReport::default();
    for chunk in read_manifest(manifest)?.chunks(1000) {
        let mut batch = rocksdb::WriteBatch::default();
        let mut pending = storage::Pending::default();
        for removed in chunk {
            let key = manager_db::encode_seq_key(removed.key.0, removed.key.1)?;
            if archive.db.db().get_cf(&targets, key)?.is_some() {
                report.already_present += 1;
                continue;
            }
            let kept_key = manager_db::encode_seq_key(removed.kept.0, removed.kept.1)?;
            let Some(bytes) = archive.db.db().get_cf(&targets, kept_key)? else {
                report.kept_missing += 1;
                continue;
            };
            let kept = archive.storage.decode_hot(&archive.db, &bytes)?;
            let message = reconstruct(&kept, removed)?;
            archive
                .storage
                .stage_target(&archive.db, &message, &mut batch, &mut pending)?;
            if let Some(refs) = &removed.observations {
                batch.put_cf(&observations, key, refs);
            }
            report.restored += 1;
        }
        archive.db.db().write_opt(batch, &sync())?;
        archive.storage.published(pending);
    }
    Ok(report)
}

#[cfg(test)]
mod tests;

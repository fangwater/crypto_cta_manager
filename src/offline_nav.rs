//! Offline NAV: a separate read-only system fed by per-account exports.
//!
//! Only rows that enter FIFO (nonzero `amount_update`) and the immutable
//! ownership anchors leave the trading host. Order lifecycle rows, credentials
//! and Exec connections are never copied.
use crate::config::{AppConfig, QuoteFeeRates};
use crate::model::{UNIFORM_ORDERS_CF, decode_uniform_order};
use crate::nav::allocation::AllocationSnapshot;
use crate::snapshot::{PositionSnapshot, SnapshotPosition, StrategyPositionSnapshot};
use crate::{nav, postgres, rocks_source};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use rocksdb::{DB, Options, WriteBatch};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

mod fees;
mod funding;
pub mod history;
pub mod labels;
pub mod roles;
pub mod serve;
mod session;
pub mod settings;

const FORMAT: &str = "cta-offline-nav";
/// The trading host is the durable source, so superseded copies are redundant.
const KEEP_GENERATIONS: usize = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Opening {
    pub symbol: String,
    pub venue_code: i16,
    pub quantity: f64,
    pub reference_price: Option<f64>,
}

/// Everything besides fills that the same NAV calculation needs.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Meta {
    pub format: String,
    pub source_id: String,
    pub account: String,
    pub venue: String,
    pub db_identity: String,
    pub uniform_revision: u64,
    pub exported_at_us: i64,
    pub maker_fee_rate: f64,
    pub taker_fee_rate: f64,
    pub quote_fee_rates: BTreeMap<String, QuoteFeeRates>,
    pub snapshot_ts_us: Option<i64>,
    pub opening: Vec<Opening>,
    /// Per-strategy opening positions; online starts here when it has them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy_opening: Option<StrategyPositionSnapshot>,
    pub allocations: Vec<AllocationSnapshot>,
    /// The three fields above in a lossless encoding. Reading JSON numbers can be
    /// off by one bit here, and restated snapshots are bound to exact fingerprints.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub exact: String,
}

impl Meta {
    fn seal(&mut self) -> Result<()> {
        let fields = (&self.opening, &self.strategy_opening, &self.allocations);
        self.exact = B64.encode(rmp_serde::to_vec_named(&fields)?);
        Ok(())
    }

    fn restore(&mut self) -> Result<()> {
        if !self.exact.is_empty() {
            (self.opening, self.strategy_opening, self.allocations) =
                rmp_serde::from_slice(&B64.decode(&self.exact)?)?;
        }
        Ok(())
    }

    fn strategy_opening(&self) -> Option<&StrategyPositionSnapshot> {
        self.strategy_opening
            .as_ref()
            .filter(|s| self.snapshot_ts_us.is_none_or(|ts| s.snapshot_ts_us >= ts))
    }

    /// The opening the synced calculation starts from, chosen as online does.
    pub fn anchor(&self) -> Result<Option<(i64, Vec<Opening>)>> {
        if let Some(strategy) = self.strategy_opening() {
            let account = strategy.account_snapshot()?;
            let positions = account.positions.into_iter().map(opening).collect();
            return Ok(Some((account.snapshot_ts_us, positions)));
        }
        Ok(self.snapshot_ts_us.map(|ts| (ts, self.opening.clone())))
    }
}

fn opening(p: SnapshotPosition) -> Opening {
    Opening {
        symbol: p.symbol,
        venue_code: p.venue_code,
        quantity: p.quantity,
        reference_price: p.reference_price,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Totals {
    pub scanned_rows: u64,
    pub fills: u64,
    /// Fills whose Maker/Taker role is not stored in the fill itself.
    pub fills_without_role: u64,
    pub first_fill_us: Option<i64>,
    pub last_fill_us: Option<i64>,
    /// Earliest fill or opening per symbol, for the candle download.
    pub symbols: BTreeMap<String, i64>,
    pub sha256: String,
}

/// Leading fills an importer holds, proven by their count and running checksum.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Held {
    pub fills: u64,
    pub sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Line {
    Meta(Box<Meta>),
    /// The first fills are omitted: the receiver already holds exactly these.
    Base(Held),
    Fill(String, String),
    End(Totals),
}

/// Meta plus totals, stored beside an imported replica.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub meta: Meta,
    pub totals: Totals,
    /// Exported history only: last trade of the symbols that are flat at its end,
    /// which need no prices or funding rates afterwards.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub closed: BTreeMap<String, i64>,
    /// Exported history only: what Binance charged, from its own file.
    #[serde(skip)]
    pub fees: Option<std::sync::Arc<fees::Fees>>,
}

impl Account {
    /// Where exported history ends and synced fills begin, with the positions
    /// held there. Without a snapshot the synced part starts flat at its first
    /// fill; the cut is the second before it, as exports have whole seconds.
    pub fn cut(&self) -> Result<Option<(i64, Vec<Opening>)>> {
        const SECOND_US: i64 = 1_000_000;
        Ok(self.meta.anchor()?.or_else(|| {
            let first = self.totals.first_fill_us?;
            Some(((first.div_euclid(SECOND_US) - 1) * SECOND_US, Vec::new()))
        }))
    }
}

fn hash_row(hash: &mut Sha256, key: &[u8], value: &[u8]) {
    hash.update((key.len() as u64).to_be_bytes());
    hash.update(key);
    hash.update((value.len() as u64).to_be_bytes());
    hash.update(value);
}

fn observe(totals: &mut Totals, key: &[u8], value: &[u8]) -> Result<bool> {
    let event = decode_uniform_order(key, value)?;
    totals.scanned_rows += 1;
    // NaN and negative quantities stay in, so replay reports them as online does.
    if event.amount_update == 0.0 {
        return Ok(false);
    }
    totals.fills += 1;
    totals.fills_without_role += u64::from(event.fill_liquidity.is_none());
    let ts = event.update_ts_us;
    totals.first_fill_us = Some(totals.first_fill_us.map_or(ts, |old| old.min(ts)));
    totals.last_fill_us = Some(totals.last_fill_us.map_or(ts, |old| old.max(ts)));
    let symbol = crate::exec_routing::target_symbol(&event.symbol, event.venue_code).to_string();
    totals
        .symbols
        .entry(symbol)
        .and_modify(|old| *old = (*old).min(ts))
        .or_insert(ts);
    Ok(true)
}

/// Fill lines as one gzip member. A large account has millions of fills and the
/// trading host has little spare memory, so they are never held uncompressed.
struct Spool(GzEncoder<Vec<u8>>);

impl Spool {
    fn new() -> Self {
        Self(GzEncoder::new(Vec::new(), Compression::fast()))
    }

    fn add(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        write_line(&mut self.0, &Line::Fill(B64.encode(key), B64.encode(value)))
    }
}

struct Collected {
    fills: Vec<u8>,
    /// Set when the receiver's fills are an unchanged prefix, omitted from `fills`.
    base: Option<Held>,
    totals: Totals,
    revision: u64,
}

/// Every row that enters FIFO, in key order, from one frozen source view.
fn collect(store: &Path, held: Option<&Held>) -> Result<Collected> {
    let mut spool = Spool::new();
    let mut base = None;
    let mut totals = Totals::default();
    let mut hash = Sha256::new();
    let scan = rocks_source::visit_uniform_history(
        store,
        &[(UNIFORM_ORDERS_CF.to_string(), None)],
        Default::default(),
        |_, key, value| {
            if observe(&mut totals, key, value)? {
                hash_row(&mut hash, key, value);
                spool.add(key, value)?;
                if let Some(held) = held.filter(|held| held.fills == totals.fills)
                    && hex::encode(hash.clone().finalize()) == held.sha256
                {
                    base = Some(held.clone());
                    spool = Spool::new();
                }
            }
            Ok(false)
        },
    )?
    .context("uniform history changed during export")?;
    totals.sha256 = hex::encode(hash.finalize());
    Ok(Collected {
        fills: spool.0.finish()?,
        base,
        totals,
        revision: scan.revision,
    })
}

/// Stream one account to `output`. Reads PostgreSQL and a RocksDB secondary;
/// writes nothing on the host except the secondary's temporary scratch.
/// Fills the receiver provably `held` already are not sent again.
pub async fn export(
    config: AppConfig,
    source_id: &str,
    held: Option<&Held>,
    output: impl Write,
) -> Result<Totals> {
    let pool = postgres::connect(&config.database_url()?, 1).await?;
    let config = config.with_fee_rates(&postgres::load_fee_rates(&pool).await?);
    let source = config
        .sources
        .iter()
        .find(|source| source.id == source_id)
        .context("source is not configured")?;
    ensure!(
        source.venue == "binance-futures" && !source.is_paper(),
        "offline NAV currently supports Binance USD-M accounts only"
    );
    let strategy_opening =
        postgres::load_latest_strategy_position_snapshot(&pool, source_id).await?;
    let snapshot = postgres::load_latest_position_snapshot(&pool, source_id).await?;
    let allocations = nav::allocation::load(&pool)
        .await?
        .remove(source_id)
        .map(|rows| rows.as_ref().clone())
        .unwrap_or_default();
    pool.close().await;
    let fees = source.nav_fee_rates()?;
    let mut meta = Meta {
        format: FORMAT.into(),
        source_id: source.id.clone(),
        account: source.display_name().to_string(),
        venue: source.venue.clone(),
        db_identity: fs::read_to_string(source.rocksdb_path.join("IDENTITY"))?
            .trim()
            .to_string(),
        uniform_revision: 0,
        exported_at_us: crate::kline::now_us(),
        maker_fee_rate: fees.maker,
        taker_fee_rate: fees.taker,
        quote_fee_rates: fees.by_quote,
        snapshot_ts_us: snapshot.as_ref().map(|s| s.snapshot_ts_us),
        opening: snapshot
            .into_iter()
            .flat_map(|s| s.positions)
            .map(opening)
            .collect(),
        strategy_opening,
        allocations,
        exact: String::new(),
    };
    meta.seal()?;
    let mut collected = {
        // Dropping the session removes the secondary's scratch directory.
        let protected: Vec<_> = config
            .sources
            .iter()
            .map(|source| source.rocksdb_path.as_path())
            .chain([config.kline.rocksdb_path.as_path()])
            .collect();
        let _session = rocks_source::configure_source_readers(&std::env::temp_dir(), &protected)?;
        collect(&source.rocksdb_path, held)?
    };
    meta.uniform_revision = collected.revision;
    let account = meta.opening.iter().map(|p| &p.symbol);
    let account = account.zip(std::iter::repeat(meta.snapshot_ts_us.unwrap_or_default()));
    // Offsetting strategies hold positions the account does not.
    let strategies = meta
        .strategy_opening()
        .into_iter()
        .flat_map(|s| s.positions.iter().map(|p| (&p.symbol, s.snapshot_ts_us)));
    for (symbol, ts) in account.chain(strategies) {
        let first = collected.totals.symbols.entry(symbol.clone()).or_insert(ts);
        *first = (*first).min(ts);
    }
    write_export(&meta, &collected, output)?;
    Ok(collected.totals)
}

fn write_line(output: &mut impl Write, line: &Line) -> Result<()> {
    serde_json::to_writer(&mut *output, line)?;
    output.write_all(b"\n")?;
    Ok(())
}

/// Three gzip members: what precedes the fills, the fills, and the totals.
fn write_export(meta: &Meta, collected: &Collected, mut output: impl Write) -> Result<()> {
    let mut head = GzEncoder::new(&mut output, Compression::fast());
    write_line(&mut head, &Line::Meta(Box::new(meta.clone())))?;
    if let Some(base) = &collected.base {
        write_line(&mut head, &Line::Base(base.clone()))?;
    }
    head.finish()?;
    output.write_all(&collected.fills)?;
    let mut tail = GzEncoder::new(&mut output, Compression::fast());
    write_line(&mut tail, &Line::End(collected.totals.clone()))?;
    tail.finish()?;
    output.flush()?;
    Ok(())
}

fn safe_id(id: &str) -> Result<&str> {
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "unsafe source id"
    );
    Ok(id)
}

fn accounts_dir(data: &Path) -> PathBuf {
    data.join("accounts")
}

/// Currently published generation of an account.
pub fn current(data: &Path, source_id: &str) -> Result<Option<PathBuf>> {
    let root = accounts_dir(data).join(safe_id(source_id)?);
    match fs::read_link(root.join("current")) {
        Ok(target) => Ok(Some(root.join(target))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn read_account(generation: &Path) -> Result<Account> {
    let mut account: Account = serde_json::from_slice(&fs::read(generation.join("account.json"))?)
        .with_context(|| format!("invalid account record in {}", generation.display()))?;
    account.meta.restore()?;
    if account.meta.db_identity == history::IDENTITY {
        account.fees = Some(std::sync::Arc::new(fees::read(generation)?));
    }
    Ok(account)
}

/// A fills-only store being written in key order.
struct Replica {
    db: DB,
    batch: WriteBatch,
    hash: Sha256,
    totals: Totals,
    previous: Vec<u8>,
}

impl Replica {
    fn create(dir: &Path, revision: u64) -> Result<Self> {
        let mut options = Options::default();
        options.create_if_missing(true);
        options.create_missing_column_families(true);
        let db = DB::open_cf(
            &options,
            dir.join("persist_manager"),
            ["default", UNIFORM_ORDERS_CF],
        )?;
        db.put(b"uniform_orders_revision", revision.to_be_bytes())?;
        Ok(Self {
            db,
            batch: WriteBatch::default(),
            hash: Sha256::new(),
            totals: Totals::default(),
            previous: Vec::new(),
        })
    }

    fn cf(&self) -> Result<&rocksdb::ColumnFamily> {
        self.db
            .cf_handle(UNIFORM_ORDERS_CF)
            .context("missing uniform_orders")
    }

    fn add(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        ensure!(
            key > self.previous.as_slice(),
            "export rows are not in key order"
        );
        ensure!(
            observe(&mut self.totals, key, value)?,
            "export has a non-fill"
        );
        hash_row(&mut self.hash, key, value);
        let cf = self
            .db
            .cf_handle(UNIFORM_ORDERS_CF)
            .context("missing uniform_orders")?;
        self.batch.put_cf(cf, key, value);
        self.previous = key.to_vec();
        if self.batch.len() >= 4096 {
            self.db.write(std::mem::take(&mut self.batch))?;
        }
        Ok(())
    }

    fn held(&self) -> Held {
        Held {
            fills: self.totals.fills,
            sha256: hex::encode(self.hash.clone().finalize()),
        }
    }

    fn finish(mut self) -> Result<Totals> {
        self.db.write(std::mem::take(&mut self.batch))?;
        self.db.flush_cf(self.cf()?)?;
        self.db.flush()?;
        self.totals.sha256 = self.held().sha256;
        Ok(self.totals)
    }
}

fn write_account(dir: &Path, account: &Account) -> Result<()> {
    let mut file = fs::File::create(dir.join("account.json"))?;
    file.write_all(&serde_json::to_vec_pretty(account)?)?;
    file.sync_all()?;
    Ok(())
}

/// What the next export for this account may leave out.
pub fn held(data: &Path, source_id: &str) -> Result<Option<Held>> {
    let Some(generation) = current(data, source_id)? else {
        return Ok(None);
    };
    let totals = read_account(&generation)?.totals;
    Ok(Some(Held {
        fills: totals.fills,
        sha256: totals.sha256,
    }))
}

/// Verify a complete export and publish it as a new immutable generation.
/// A truncated or altered file never replaces the current one.
pub fn import(data: &Path, input: impl Read) -> Result<Account> {
    ensure!(data.is_absolute(), "data directory must be absolute");
    let mut lines = BufReader::new(MultiGzDecoder::new(input)).lines();
    let first = lines.next().context("export is empty")??;
    let Line::Meta(mut meta) = serde_json::from_str(&first)? else {
        bail!("export has no header")
    };
    meta.restore()?;
    ensure!(meta.format == FORMAT, "unknown export format");
    let root = accounts_dir(data).join(safe_id(&meta.source_id)?);
    fs::create_dir_all(&root)?;
    let staging = tempfile::Builder::new()
        .prefix(".import-")
        .tempdir_in(&root)?;
    let mut replica = Replica::create(staging.path(), meta.uniform_revision)?;
    let mut end = None;
    for line in lines {
        ensure!(end.is_none(), "export continues after its end marker");
        match serde_json::from_str(&line?)? {
            Line::Base(base) => {
                ensure!(replica.totals.fills == 0, "misplaced base marker");
                let generation = current(data, &meta.source_id)?.context("no account to extend")?;
                let old = DB::open_cf_for_read_only(
                    &Options::default(),
                    generation.join("persist_manager"),
                    ["default", UNIFORM_ORDERS_CF],
                    false,
                )?;
                let cf = old
                    .cf_handle(UNIFORM_ORDERS_CF)
                    .context("missing uniform_orders")?;
                for row in old.iterator_cf(cf, rocksdb::IteratorMode::Start) {
                    let (key, value) = row?;
                    replica.add(&key, &value)?;
                }
                ensure!(
                    replica.held() == base,
                    "export extends fills that are not the current ones"
                );
            }
            Line::Fill(key, value) => replica.add(&B64.decode(key)?, &B64.decode(value)?)?,
            Line::End(totals) => end = Some(totals),
            Line::Meta(_) => bail!("export has two headers"),
        }
    }
    let totals = replica.finish()?;
    let end = end.context("export is truncated")?;
    ensure!(
        (totals.fills, &totals.sha256) == (end.fills, &end.sha256),
        "export content does not match its checksum"
    );
    let account = Account {
        meta: *meta,
        totals: end,
        closed: BTreeMap::new(),
        fees: None,
    };
    if let Some(current) = current(data, &account.meta.source_id)? {
        let old = read_account(&current)?;
        ensure!(
            old.meta.db_identity == account.meta.db_identity,
            "the Exec database was replaced; review before importing"
        );
        ensure!(
            old.meta.exported_at_us < account.meta.exported_at_us,
            "a newer export is already imported"
        );
        ensure!(
            old.totals.fills <= account.totals.fills
                || old.meta.uniform_revision != account.meta.uniform_revision,
            "fills disappeared without a history revision; review before importing"
        );
    }
    write_account(staging.path(), &account)?;
    let name = format!("gen-{:020}", account.meta.exported_at_us);
    fs::rename(staging.keep(), root.join(&name))?;
    let next = root.join("current.next");
    let _ = fs::remove_file(&next);
    std::os::unix::fs::symlink(&name, &next)?;
    fs::rename(&next, root.join("current"))?;
    fs::File::open(&root)?.sync_all()?;
    prune(&root)?;
    Ok(account)
}

/// Remove only this program's own superseded generations.
fn prune(root: &Path) -> Result<()> {
    let mut generations: Vec<_> = fs::read_dir(root)?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with("gen-"))
        .collect();
    generations.sort_unstable();
    let excess = generations.len().saturating_sub(KEEP_GENERATIONS);
    for name in &generations[..excess] {
        fs::remove_dir_all(root.join(name))?;
    }
    Ok(())
}

/// Rebuild the online calculation's inputs from an imported generation.
pub fn load(generation: &Path) -> Result<(Account, nav::NavTimelineCache)> {
    load_with_roles(generation, None)
}

/// `roles` is a file made by [`roles::import`]; it need not exist.
fn load_with_roles(
    generation: &Path,
    roles: Option<&Path>,
) -> Result<(Account, nav::NavTimelineCache)> {
    let account = read_account(generation)?;
    let meta = &account.meta;
    let mut config: AppConfig = toml::from_str(&toml::to_string(&serde_json::json!({
        "database": { "url_env": "OFFLINE_NAV_HAS_NO_DATABASE" },
        "sources": [{
            "id": meta.source_id,
            "account": meta.account,
            "venue": meta.venue,
            "rocksdb_path": generation.join("persist_manager"),
        }],
    }))?)?;
    let source = &mut config.sources[0];
    source.maker_fee_rate = Some(meta.maker_fee_rate);
    source.taker_fee_rate = Some(meta.taker_fee_rate);
    source.quote_fee_rates = meta.quote_fee_rates.clone();
    let mut histories = nav::load_nav_source_histories(&config, &[])?;
    if let Some(path) = roles {
        nav::set_missing_roles(&mut histories, &roles::read(path, meta)?);
    }
    nav::allocation::attach(
        &mut histories,
        &BTreeMap::from([(
            meta.source_id.clone(),
            std::sync::Arc::new(meta.allocations.clone()),
        )]),
    );
    let mut snapshots = nav::SourcePositionSnapshots::new();
    if let Some(snapshot_ts_us) = meta.snapshot_ts_us {
        let snapshot = PositionSnapshot {
            source_id: meta.source_id.clone(),
            snapshot_ts_us,
            positions: meta
                .opening
                .iter()
                .map(|p| SnapshotPosition {
                    symbol: p.symbol.clone(),
                    venue_code: p.venue_code,
                    quantity: p.quantity,
                    reference_price: p.reference_price,
                })
                .collect(),
        };
        snapshot.validate()?;
        snapshots.insert(meta.source_id.clone(), snapshot);
    }
    let strategies = meta
        .strategy_opening
        .iter()
        .map(|s| (meta.source_id.clone(), s.clone()))
        .collect::<nav::SourceStrategyPositionSnapshots>();
    let cache = nav::NavTimelineCache::build(
        config,
        std::sync::Arc::new(snapshots),
        std::sync::Arc::new(strategies),
        std::sync::Arc::new(histories),
    )?;
    Ok((account, cache))
}

#[cfg(test)]
#[path = "offline_nav/tests.rs"]
mod tests;

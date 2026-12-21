use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rocksdb::{
    BlockBasedOptions, Cache, DBCompressionType, DBWithThreadMode, MultiThreaded, Options,
};

const MANAGER_CACHE_BYTES: usize = 96 * 1024 * 1024;

pub type ManagerRocksDb = DBWithThreadMode<MultiThreaded>;

pub const DEFAULT_CF: &str = "default";
pub const POSITION_UPDATES_CF: &str = "position_updates";
// The automatic WAL threshold scales with every symbol CF. On hosts with
// hundreds of quiet CFs that can exceed the entire disk. This soft threshold
// lets RocksDB flush the oldest pinned memtables and retire its own logs.
const MANAGER_WAL_FLUSH_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone)]
pub struct ManagerDb {
    db: Arc<ManagerRocksDb>,
    cache: Cache,
    path: PathBuf,
}

impl ManagerDb {
    pub fn open(path: &Path) -> Result<Self> {
        std::fs::create_dir_all(path)
            .with_context(|| format!("failed to create Manager RocksDB {}", path.display()))?;

        let db_opts = db_options();
        let mut existing = match ManagerRocksDb::list_cf(&db_opts, path) {
            Ok(names) if !names.is_empty() => names,
            _ => vec![DEFAULT_CF.to_string()],
        };
        if existing.iter().any(|f| {
            matches!(
                f.as_str(),
                "uniform_orders" | "order_updates" | "trade_updates"
            )
        }) {
            bail!("ManagerDb must never open an Exec persist_manager store for writing");
        }
        if !existing.iter().any(|name| name == POSITION_UPDATES_CF) {
            existing.push(POSITION_UPDATES_CF.to_string());
        }
        let cache = Cache::new_lru_cache(MANAGER_CACHE_BYTES);
        let cf_opts = existing
            .iter()
            .map(|name| (name.as_str(), cached_options(cf_options(), &cache)))
            .collect::<Vec<_>>();
        let db = ManagerRocksDb::open_cf_with_opts(&db_opts, path, cf_opts)
            .with_context(|| format!("failed to open Manager RocksDB {}", path.display()))?;
        Ok(Self {
            db: Arc::new(db),
            cache,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn db(&self) -> &ManagerRocksDb {
        self.db.as_ref()
    }

    pub fn ensure_column_family(&self, name: &str) -> Result<()> {
        if self.db.cf_handle(name).is_some() {
            return Ok(());
        }
        self.db
            .create_cf(name, &cached_options(cf_options(), &self.cache))
            .with_context(|| format!("failed to create Manager column family {name}"))?;
        Ok(())
    }

    pub(crate) fn log_memory(&self) {
        let Ok(mut usage) = rocksdb::perf::MemoryUsageBuilder::new() else {
            return;
        };
        usage.add_db(self.db());
        if let Ok(stats) = usage.build() {
            tracing::info!(
                block_cache_bytes = self.cache.get_usage(),
                pinned_cache_bytes = self.cache.get_pinned_usage(),
                memtable_bytes = stats.approximate_mem_table_total(),
                table_reader_bytes = stats.approximate_mem_table_readers_total(),
                "Manager RocksDB memory estimate"
            );
        }
    }

    pub fn column_families(&self) -> Result<Vec<String>> {
        ManagerRocksDb::list_cf(&db_options(), &self.path).with_context(|| {
            format!(
                "failed to list Manager column families {}",
                self.path.display()
            )
        })
    }
}

/// Process memory from `/proc/self/status`, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct ProcessMemory {
    rss: Option<u64>,
    swap: Option<u64>,
    rss_anon: Option<u64>,
    rss_shmem: Option<u64>,
}

fn parse_proc_status(status: &str) -> ProcessMemory {
    let mut memory = ProcessMemory::default();
    for line in status.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let slot = match name {
            "VmRSS" => &mut memory.rss,
            "VmSwap" => &mut memory.swap,
            "RssAnon" => &mut memory.rss_anon,
            "RssShmem" => &mut memory.rss_shmem,
            _ => continue,
        };
        *slot = value
            .trim()
            .strip_suffix("kB")
            .and_then(|kib| kib.trim().parse::<u64>().ok())
            .map(|kib| kib * 1024);
    }
    memory
}

/// One INFO line of process-level memory, logged with the RocksDB estimates:
/// kernel RSS/swap, glibc heap accounting and in-process minute cache sizes.
pub(crate) fn log_process_memory() {
    let memory = std::fs::read_to_string("/proc/self/status")
        .map(|status| parse_proc_status(&status))
        .unwrap_or_default();
    // (arena, mmap, in use, free) bytes summed over every glibc arena.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    let heap = {
        // SAFETY: mallinfo2 only reads allocator statistics.
        let info = unsafe { libc::mallinfo2() };
        Some((info.arena, info.hblkhd, info.uordblks, info.fordblks))
    };
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    let heap: Option<(usize, usize, usize, usize)> = None;
    let klines = crate::kline::memory_cache_stats();
    tracing::info!(
        vm_rss_bytes = memory.rss,
        vm_swap_bytes = memory.swap,
        rss_anon_bytes = memory.rss_anon,
        rss_shmem_bytes = memory.rss_shmem,
        malloc_arena_bytes = heap.map(|h| h.0),
        malloc_mmap_bytes = heap.map(|h| h.1),
        malloc_in_use_bytes = heap.map(|h| h.2),
        malloc_free_bytes = heap.map(|h| h.3),
        kline_cache_symbols = klines.symbols,
        kline_cache_candles = klines.candles,
        kline_cache_priced_windows = klines.priced_windows,
        kline_cache_busy_symbols = klines.busy_symbols,
        "Manager process memory"
    );
}

pub fn encode_ts_key(ts_us: i64) -> [u8; 8] {
    ts_us.to_be_bytes()
}

pub fn encode_seq_key(received_at_us: i64, seq: u32) -> Result<[u8; 12]> {
    if received_at_us <= 0 {
        bail!("Manager RocksDB sequence key timestamp must be positive");
    }
    let mut bytes = [0u8; 12];
    bytes[0..8].copy_from_slice(&received_at_us.to_be_bytes());
    bytes[8..12].copy_from_slice(&seq.to_be_bytes());
    Ok(bytes)
}

pub fn decode_seq_key(bytes: &[u8]) -> Option<(i64, u32)> {
    if bytes.len() != 12 {
        return None;
    }
    Some((
        i64::from_be_bytes(bytes.get(0..8)?.try_into().ok()?),
        u32::from_be_bytes(bytes.get(8..12)?.try_into().ok()?),
    ))
}

pub fn db_options() -> Options {
    let mut opts = Options::default();
    opts.create_if_missing(true);
    opts.create_missing_column_families(true);
    opts.set_max_total_wal_size(MANAGER_WAL_FLUSH_BYTES);
    // The host-global Manager store can accumulate tens of thousands of SST
    // files. Keep RocksDB from opening every file at once during startup.
    opts.set_max_open_files(4096);
    opts.set_compression_type(DBCompressionType::Lz4);
    opts
}

// Block cache includes evictable index/filter blocks. SST handle lifetime,
// WAL recovery and the amount of data in a memtable are separate concerns.
pub(crate) fn cached_options(mut opts: Options, cache: &Cache) -> Options {
    let mut table = BlockBasedOptions::default();
    table.set_block_cache(cache);
    table.set_cache_index_and_filter_blocks(true);
    table.set_pin_top_level_index_and_filter(false);
    opts.set_block_based_table_factory(&table);
    // Many quiet symbol CFs and WAL generations never fill a 1 MiB arena.
    opts.set_arena_block_size(256 * 1024);
    opts
}

pub fn cf_options() -> Options {
    let mut opts = Options::default();
    opts.set_max_open_files(4096);
    opts.set_compression_type(DBCompressionType::Lz4);
    opts
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn manager_sets_a_wal_threshold_independent_of_symbol_count() {
        let dir = TempDir::new().unwrap();
        let db = ManagerDb::open(dir.path()).unwrap();
        db.ensure_column_family("BTCUSDT:binance-futures").unwrap();
        let options = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("OPTIONS-")
            })
            .max()
            .unwrap();
        let contents = std::fs::read_to_string(options).unwrap();
        assert!(
            contents
                .lines()
                .any(|line| line.trim() == format!("max_total_wal_size={MANAGER_WAL_FLUSH_BYTES}"))
        );
    }

    #[test]
    fn process_memory_reads_status_fields_in_bytes() {
        let memory = parse_proc_status(
            "Name:\tcta_web\nVmRSS:\t  2048 kB\nRssAnon:\t  1536 kB\n\
             RssFile:\t 512 kB\nRssShmem:\t      0 kB\nVmSwap:\t  10 kB\n",
        );
        assert_eq!(
            memory,
            ProcessMemory {
                rss: Some(2048 * 1024),
                swap: Some(10 * 1024),
                rss_anon: Some(1536 * 1024),
                rss_shmem: Some(0),
            }
        );
        assert_eq!(parse_proc_status(""), ProcessMemory::default());
        log_process_memory();
    }

    #[test]
    fn sequence_keys_stay_ordered_within_the_same_microsecond() {
        let first = encode_seq_key(1_700_000_000_000_001, 0).unwrap();
        let second = encode_seq_key(1_700_000_000_000_001, 1).unwrap();
        let later = encode_seq_key(1_700_000_000_000_002, 0).unwrap();
        assert!(first.as_slice() < second.as_slice());
        assert!(second.as_slice() < later.as_slice());
        assert_eq!(decode_seq_key(&second), Some((1_700_000_000_000_001, 1)));
    }

    #[test]
    fn dynamic_and_reopened_families_charge_one_cache() {
        let dir = TempDir::new().unwrap();
        for phase in 0..2 {
            let db = ManagerDb::open(dir.path()).unwrap();
            for name in ["one", "two"] {
                db.ensure_column_family(name).unwrap();
                let cf = db.db().cf_handle(name).unwrap();
                if phase == 0 {
                    db.db().put_cf(&cf, b"key", name.as_bytes()).unwrap();
                    db.db().flush_cf(&cf).unwrap();
                }
                let before = db.cache.get_usage();
                assert_eq!(
                    db.db().get_cf(&cf, b"key").unwrap().unwrap(),
                    name.as_bytes()
                );
                assert!(db.cache.get_usage() > before);
            }
            db.log_memory();
        }
    }

    #[test]
    fn opens_existing_column_families_and_creates_position_updates() {
        let dir = TempDir::new().unwrap();
        let first = ManagerDb::open(dir.path()).unwrap();
        first
            .ensure_column_family("BTCUSDT:binance-futures")
            .unwrap();
        drop(first);

        let second = ManagerDb::open(dir.path()).unwrap();
        let names = second.column_families().unwrap();
        assert!(names.iter().any(|name| name == POSITION_UPDATES_CF));
        assert!(names.iter().any(|name| name == "BTCUSDT:binance-futures"));
    }
}

use super::*;
use crate::rocks_source::visit_from;
use std::sync::atomic::Ordering;

fn primary(path: &Path, families: &[&str]) -> DB {
    let mut options = Options::default();
    options.create_if_missing(true);
    options.create_missing_column_families(true);
    DB::open_cf(&options, path, families).unwrap()
}

fn pool(root: &Path) -> ReaderPool {
    ReaderPool {
        registry: Mutex::new(Registry {
            root: Some(root.to_owned()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn rows(pool: &ReaderPool, path: &Path, family: &str) -> BTreeMap<Vec<u8>, Vec<u8>> {
    pool.read(path, &[family.into()], |db| {
        let Some(cf) = db.cf_handle(family) else {
            return Ok(BTreeMap::new());
        };
        db.iterator_cf(cf, rocksdb::IteratorMode::Start)
            .map(|row| {
                let (key, value) = row?;
                Ok((key.into_vec(), value.into_vec()))
            })
            .collect()
    })
    .unwrap()
}

#[test]
fn catches_up_live_wal_and_late_keys_without_reopening() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("primary");
    let db = primary(&path, &["fills", "unused"]);
    let cf = db.cf_handle("fills").unwrap();
    db.put_cf(cf, b"200", b"first").unwrap();
    let pool = pool(&tmp.path().join("readers"));
    assert_eq!(rows(&pool, &path, "fills")[b"200".as_slice()], b"first");
    for i in 0..3 {
        db.put_cf(cf, b"100", format!("late-{i}")).unwrap();
        db.put_cf(cf, b"300", format!("tail-{i}")).unwrap();
        let actual = rows(&pool, &path, "fills");
        assert_eq!(actual[b"100".as_slice()], format!("late-{i}").as_bytes());
        assert_eq!(actual[b"300".as_slice()], format!("tail-{i}").as_bytes());
    }
    assert_eq!(pool.opens.load(Ordering::Relaxed), 1);
    let registry = pool.registry.lock().unwrap();
    let slot = registry
        .entries
        .values()
        .next()
        .unwrap()
        .reader
        .lock()
        .unwrap();
    assert_eq!(
        slot.as_ref().unwrap().families,
        BTreeSet::from(["default".into(), "fills".into()])
    );
    // Primary remains writable; secondary holds no primary write lock.
    db.put_cf(cf, b"400", b"live").unwrap();
}

#[test]
fn unchanged_refreshes_do_not_reread_the_retained_wal() {
    fn thread_read_bytes() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .unwrap()
            .lines()
            .find_map(|line| {
                line.strip_prefix("rchar:")
                    .map(|n| n.trim().parse().unwrap())
            })
            .unwrap()
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("primary");
    let db = primary(&path, &["fills"]);
    let payload = vec![7_u8; 64 * 1024];
    for _ in 0..128 {
        db.put_cf(db.cf_handle("fills").unwrap(), b"key", &payload)
            .unwrap();
    }
    let pool = pool(&tmp.path().join("readers"));
    let before = thread_read_bytes();
    pool.read(&path, &["fills".into()], |_| Ok(())).unwrap();
    let first = thread_read_bytes() - before;
    let before = thread_read_bytes();
    for _ in 0..4 {
        pool.read(&path, &["fills".into()], |_| Ok(())).unwrap();
    }
    let steady = thread_read_bytes() - before;
    eprintln!("secondary WAL I/O: initial_read_bytes={first}, four_refresh_read_bytes={steady}");
    assert!(
        first >= 4 * 1024 * 1024,
        "fixture must exercise WAL recovery"
    );
    assert!(
        steady < first / 2,
        "unchanged refreshes reread retained WAL"
    );
    assert_eq!(pool.opens.load(Ordering::Relaxed), 1);
}

#[test]
fn survives_flush_compaction_and_primary_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("primary");
    let pool = pool(&tmp.path().join("readers"));
    {
        let db = primary(&path, &["fills"]);
        db.put_cf(db.cf_handle("fills").unwrap(), b"key", b"old")
            .unwrap();
        rows(&pool, &path, "fills");
        db.flush_cf(db.cf_handle("fills").unwrap()).unwrap();
        db.put_cf(db.cf_handle("fills").unwrap(), b"key", b"new")
            .unwrap();
        db.flush_cf(db.cf_handle("fills").unwrap()).unwrap();
        db.compact_range_cf(db.cf_handle("fills").unwrap(), None::<&[u8]>, None::<&[u8]>);
        assert_eq!(rows(&pool, &path, "fills")[b"key".as_slice()], b"new");
    }
    let db = primary(&path, &["fills"]);
    db.put_cf(db.cf_handle("fills").unwrap(), b"key", b"restarted")
        .unwrap();
    assert_eq!(rows(&pool, &path, "fills")[b"key".as_slice()], b"restarted");
    // Primary restart publishes a new OPTIONS file. Reopen once at that boundary.
    assert_eq!(pool.opens.load(Ordering::Relaxed), 2);
    rows(&pool, &path, "fills");
    assert_eq!(pool.opens.load(Ordering::Relaxed), 2);
}

#[test]
fn rebuilds_after_source_replacement_even_with_copied_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("primary");
    let pool = pool(&tmp.path().join("readers"));
    let db = primary(&path, &["fills"]);
    db.put_cf(db.cf_handle("fills").unwrap(), b"old", b"old")
        .unwrap();
    rows(&pool, &path, "fills");
    let identity = std::fs::read(path.join("IDENTITY")).unwrap();
    drop(db);
    std::fs::rename(&path, tmp.path().join("old-source")).unwrap();
    let db = primary(&path, &["fills"]);
    std::fs::write(path.join("IDENTITY"), identity).unwrap();
    db.put_cf(db.cf_handle("fills").unwrap(), b"new", b"new")
        .unwrap();
    assert_eq!(
        rows(&pool, &path, "fills"),
        BTreeMap::from([(b"new".to_vec(), b"new".to_vec())])
    );
    assert_eq!(pool.opens.load(Ordering::Relaxed), 2);
}

#[test]
fn adds_requested_families_once_and_detects_new_source_families() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("primary");
    let mut db = primary(&path, &["fills", "roles"]);
    let pool = pool(&tmp.path().join("readers"));
    rows(&pool, &path, "fills");
    rows(&pool, &path, "roles");
    rows(&pool, &path, "fills");
    assert_eq!(pool.opens.load(Ordering::Relaxed), 2);
    assert!(rows(&pool, &path, "future").is_empty());
    assert_eq!(pool.opens.load(Ordering::Relaxed), 2);
    db.create_cf("future", &Options::default()).unwrap();
    db.put_cf(db.cf_handle("future").unwrap(), b"key", b"new-cf")
        .unwrap();
    assert_eq!(rows(&pool, &path, "future")[b"key".as_slice()], b"new-cf");
    rows(&pool, &path, "fills");
    assert_eq!(pool.opens.load(Ordering::Relaxed), 3);
}

#[test]
fn does_not_reuse_a_dropped_and_recreated_family() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("primary");
    let mut db = primary(&path, &["fills"]);
    db.put_cf(db.cf_handle("fills").unwrap(), b"old", b"old")
        .unwrap();
    let pool = pool(&tmp.path().join("readers"));
    rows(&pool, &path, "fills");
    db.drop_cf("fills").unwrap();
    db.create_cf("fills", &Options::default()).unwrap();
    db.put_cf(db.cf_handle("fills").unwrap(), b"new", b"new")
        .unwrap();
    let first = pool.read(&path, &["fills".into()], |reader| {
        let cf = reader.cf_handle("fills").unwrap();
        reader
            .iterator_cf(cf, rocksdb::IteratorMode::Start)
            .map(|row| {
                let (k, v) = row?;
                Ok((k.into_vec(), v.into_vec()))
            })
            .collect::<Result<BTreeMap<_, _>>>()
    });
    // Some RocksDB builds report the dropped handle during catch-up; others
    // report it from the iterator. Either way it must never yield stale data.
    if let Ok(ref actual) = first {
        assert_eq!(
            actual,
            &BTreeMap::from([(b"new".to_vec(), b"new".to_vec())])
        );
    }
    assert_eq!(
        rows(&pool, &path, "fills"),
        BTreeMap::from([(b"new".to_vec(), b"new".to_vec())])
    );
    assert_eq!(pool.opens.load(Ordering::Relaxed), 2);
}

#[test]
fn secondary_native_catch_up_after_historical_cf_recreation() {
    for _ in 0..10 {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("primary");
        let mut db = primary(&path, &["fills"]);
        db.drop_cf("fills").unwrap();
        db.create_cf("fills", &Options::default()).unwrap();
        db.put_cf(db.cf_handle("fills").unwrap(), b"new", b"new")
            .unwrap();
        let mut options = Options::default();
        options.set_max_open_files(-1);
        let secondary =
            DB::open_cf_as_secondary(&options, &path, &tmp.path().join("secondary"), ["fills"])
                .unwrap();
        secondary.try_catch_up_with_primary().unwrap();
        assert_eq!(
            secondary
                .get_cf(secondary.cf_handle("fills").unwrap(), b"new")
                .unwrap()
                .unwrap(),
            b"new"
        );
    }
}

#[test]
fn serializes_catch_up_and_multi_cf_scans() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("primary");
    let db = primary(&path, &["fills", "roles"]);
    let families = vec!["fills".to_owned(), "roles".to_owned()];
    for name in &families {
        db.put_cf(db.cf_handle(name).unwrap(), b"key", b"before")
            .unwrap();
        db.flush_cf(db.cf_handle(name).unwrap()).unwrap();
    }
    let pool = pool(&tmp.path().join("readers"));
    let (inside_tx, inside_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let pool_ref = &pool;
        let path_ref = &path;
        let families_ref = &families;
        let first = scope.spawn(move || {
            pool_ref
                .read(path_ref, families_ref, |reader| {
                    let a = reader
                        .get_cf(reader.cf_handle("fills").unwrap(), b"key")?
                        .unwrap();
                    inside_tx.send(()).unwrap();
                    resume_rx.recv().unwrap();
                    let b = reader
                        .get_cf(reader.cf_handle("roles").unwrap(), b"key")?
                        .unwrap();
                    Ok((a, b))
                })
                .unwrap()
        });
        inside_rx.recv().unwrap();
        let mut batch = rocksdb::WriteBatch::default();
        for name in &families {
            batch.put_cf(db.cf_handle(name).unwrap(), b"key", b"after");
        }
        db.write(batch).unwrap();
        for name in &families {
            db.flush_cf(db.cf_handle(name).unwrap()).unwrap();
            db.compact_range_cf(db.cf_handle(name).unwrap(), None::<&[u8]>, None::<&[u8]>);
        }
        let second = scope.spawn(|| rows(&pool, &path, "fills"));
        resume_tx.send(()).unwrap();
        let (a, b) = first.join().unwrap();
        assert_eq!(a, b"before");
        assert_eq!(b, b"before");
        assert_eq!(second.join().unwrap()[b"key".as_slice()], b"after");
    });
    assert_eq!(pool.opens.load(Ordering::Relaxed), 1);
}

#[test]
fn scans_inclusive_overlap_and_preserves_heads_and_missing_families() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("primary");
    let db = primary(&path, &["fills", "roles"]);
    for key in [b"100", b"200", b"300"] {
        db.put_cf(db.cf_handle("fills").unwrap(), key, key).unwrap();
    }
    let pool = pool(&tmp.path().join("readers"));
    let requested = vec!["fills".into(), "roles".into(), "absent".into()];
    let requests = vec![
        ("fills".into(), Some(b"200".to_vec())),
        ("roles".into(), None),
        ("absent".into(), None),
    ];
    let mut found = Vec::new();
    let heads = pool
        .read(&path, &requested, |reader| {
            visit_from(reader, &requests, None, |_, k, _| {
                found.push(k.to_vec());
                Ok(())
            })
        })
        .unwrap();
    assert_eq!(found, [b"200".to_vec(), b"300".to_vec()]);
    assert_eq!(heads["fills"], Some(b"300".to_vec()));
    assert_eq!(heads["roles"], None);
    assert!(!heads.contains_key("absent"));

    db.put_cf(db.cf_handle("fills").unwrap(), b"200\0", b"late")
        .unwrap();
    let limits = BTreeMap::from([("fills".into(), Some(b"200".to_vec()))]);
    let mut bounded = Vec::new();
    let heads = pool
        .read(&path, &requested, |reader| {
            visit_from(reader, &requests, Some(&limits), |_, k, _| {
                bounded.push(k.to_vec());
                Ok(())
            })
        })
        .unwrap();
    assert_eq!(bounded, [b"200".to_vec()]);
    assert_eq!(heads["fills"], Some(b"200".to_vec()));
    assert_eq!(heads["roles"], None);
}

#[test]
fn rejects_removed_or_replaced_sources_during_scan() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("primary");
    let _db = primary(&path, &["fills"]);
    let pool = pool(&tmp.path().join("readers"));
    let error = pool
        .read(&path, &["fills".into()], |_| {
            std::fs::rename(&path, tmp.path().join("retired"))?;
            Ok(())
        })
        .unwrap_err();
    assert!(error.to_string().contains("source changed"));
    assert!(!path.exists());
    assert!(pool.read(&path, &["fills".into()], |_| Ok(())).is_err());
    assert!(!path.exists());
}

#[test]
fn visitor_failure_does_not_hide_repaired_records_or_reopen_reader() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("primary");
    let db = primary(&path, &["fills"]);
    let pool = pool(&tmp.path().join("readers"));
    assert!(
        pool.read(&path, &["fills".into()], |_| -> Result<()> {
            anyhow::bail!("bad payload")
        })
        .is_err()
    );
    db.put_cf(db.cf_handle("fills").unwrap(), b"fixed", b"ok")
        .unwrap();
    assert_eq!(rows(&pool, &path, "fills")[b"fixed".as_slice()], b"ok");
    assert_eq!(pool.opens.load(Ordering::Relaxed), 1);
}

#[test]
fn secondary_does_not_mutate_primary_files_and_removes_its_scratch() {
    fn files(path: &Path) -> BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(path)
            .unwrap()
            .map(|p| {
                let p = p.unwrap().path();
                (
                    p.file_name().unwrap().to_string_lossy().into_owned(),
                    std::fs::read(p).unwrap(),
                )
            })
            .collect()
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("primary");
    let db = primary(&path, &["fills"]);
    db.put_cf(db.cf_handle("fills").unwrap(), b"key", b"value")
        .unwrap();
    let before = files(&path);
    let root = tmp.path().join("readers");
    {
        let pool = pool(&root);
        rows(&pool, &path, "fills");
        rows(&pool, &path, "fills");
        assert_eq!(files(&path), before);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 0);
}

#[test]
fn refuses_scratch_inside_source_before_creating_it() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("primary");
    let _db = primary(&path, &["fills"]);
    let root = path.join("forbidden");
    let pool = pool(&root);
    assert!(pool.read(&path, &["fills".into()], |_| Ok(())).is_err());
    assert!(!root.exists());
}

#[test]
fn shared_cache_does_not_mix_identical_keys_across_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let pool = ReaderPool::monitor(&tmp.path().join("readers"), &[]).unwrap();
    let paths = ["one", "two"].map(|name| tmp.path().join(name));
    for (i, path) in paths.iter().enumerate() {
        let db = primary(path, &["fills"]);
        let cf = db.cf_handle("fills").unwrap();
        db.put_cf(cf, b"key", [i as u8; 4096]).unwrap();
        db.flush_cf(cf).unwrap();
        let before = pool.cache.get_usage();
        assert_eq!(
            rows(&pool, path, "fills")[b"key".as_slice()],
            [i as u8; 4096]
        );
        assert!(pool.cache.get_usage() > before);
    }
    pool.log_memory();
    for (i, path) in paths.iter().enumerate() {
        assert_eq!(
            rows(&pool, path, "fills")[b"key".as_slice()],
            [i as u8; 4096]
        );
    }
}

#[test]
#[ignore = "27 synthetic accounts; run alone with --nocapture"]
fn resident_secondary_cache_benchmark() {
    let tmp = tempfile::tempdir().unwrap();
    let paths: Vec<_> = (0..27).map(|i| tmp.path().join(i.to_string())).collect();
    for (i, path) in paths.iter().enumerate() {
        let db = primary(path, &["fills"]);
        let cf = db.cf_handle("fills").unwrap();
        let mut batch = rocksdb::WriteBatch::default();
        for key in 0_u32..2048 {
            batch.put_cf(cf, key.to_be_bytes(), [i as u8; 4096]);
        }
        db.write(batch).unwrap();
        db.flush_cf(cf).unwrap();
    }
    let pool = ReaderPool::monitor(&tmp.path().join("readers"), &[]).unwrap();
    let before = crate::analysis::test_anon_kib();
    for limit in [2048, 100, 100] {
        let start = Instant::now();
        for (i, path) in paths.iter().enumerate() {
            pool.read(path, &["fills".into()], |db| {
                let cf = db.cf_handle("fills").unwrap();
                let mut seen = 0;
                for row in db.iterator_cf(cf, rocksdb::IteratorMode::End).take(limit) {
                    assert_eq!(row?.1.as_ref(), &[i as u8; 4096]);
                    seen += 1;
                }
                assert_eq!(seen, limit);
                Ok(())
            })
            .unwrap();
        }
        println!(
            "sources=27 rows_per_source={limit} elapsed_ms={} cache_kib={} anon_growth_kib={}",
            start.elapsed().as_millis(),
            pool.cache.get_usage() / 1024,
            crate::analysis::test_anon_kib() as i64 - before as i64
        );
        assert!(pool.cache.get_usage() <= MONITOR_CACHE_BYTES);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn monitor_wal_keeps_exact_rows_across_pages_seeks_and_replacements() -> Result<()> {
    use crate::monitor::RECENT_COLUMN_FAMILIES;
    use rocksdb::{Direction, IteratorMode, WriteBatch};
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("primary");
    let db = primary(&path, &RECENT_COLUMN_FAMILIES);
    let families = RECENT_COLUMN_FAMILIES.map(str::to_owned);
    let pool = ReaderPool::monitor(&tmp.path().join("monitor"), &[&path])?;
    let mut batch = WriteBatch::default();
    for name in &families {
        let cf = db.cf_handle(name).unwrap();
        // Many compressible pages followed by incompressible and oversized rows.
        for k in 0..2500u32 {
            let mut value = format!("{name}-{k}").into_bytes();
            value.resize(256, k as u8);
            batch.put_cf(cf, k.to_be_bytes(), value);
        }
        let mut data = Vec::new();
        let mut r = 1u64;
        for k in 2500..=2502u32 {
            for _ in 0..30000 {
                r ^= r << 13;
                r ^= r >> 7;
                r ^= r << 17;
                data.push(r as u8);
            }
            batch.put_cf(cf, k.to_be_bytes(), &data);
        }
        batch.put_cf(cf, 3000u32.to_be_bytes(), []);
    }
    db.write(batch)?;
    let compare = |compact: bool| -> Result<()> {
        pool.read(&path, &families, |reader| {
            for name in &families {
                let cf = db.cf_handle(name).unwrap();
                let view = reader.cf_handle(name).unwrap();
                let pivot = 1020u32.to_be_bytes();
                for mode in [
                    IteratorMode::Start,
                    IteratorMode::End,
                    IteratorMode::From(&pivot, Direction::Forward),
                    IteratorMode::From(&pivot, Direction::Reverse),
                ] {
                    let mut actual = reader.iterator_cf(view, mode);
                    for row in db.iterator_cf(cf, mode) {
                        assert_eq!(actual.next().unwrap()?, row?);
                    }
                    assert!(actual.next().is_none());
                }
                assert_eq!(reader.get_cf(view, pivot)?, db.get_cf(cf, pivot)?);
            }
            if compact {
                let mem = rocksdb::perf::get_memory_usage_stats(Some(&[reader]), None)?;
                assert!(
                    mem.mem_table_total < 3 * 1024 * 1024,
                    "{}",
                    mem.mem_table_total
                );
            }
            Ok(())
        })
    };
    compare(true)?;
    for name in &families {
        let cf = db.cf_handle(name).unwrap();
        db.put_cf(cf, 1020u32.to_be_bytes(), b"late correction")?;
        db.delete_cf(cf, 1019u32.to_be_bytes())?;
        db.delete_range_cf(cf, 1050u32.to_be_bytes(), 1300u32.to_be_bytes())?;
        db.put_cf(cf, 1100u32.to_be_bytes(), b"after range delete")?;
        db.put_cf(cf, b"", b"first")?;
    }
    compare(false)?;
    for name in &families {
        let cf = db.cf_handle(name).unwrap();
        db.flush_cf(cf)?;
        db.compact_range_cf(cf, None::<&[u8]>, None::<&[u8]>);
        db.put_cf(cf, 1020u32.to_be_bytes(), b"after flush")?;
    }
    compare(false)?;
    assert_eq!(pool.opens.load(Ordering::Relaxed), 1);
    let before = rows(&pool, &path, "uniform_orders");
    drop(db);
    let mut reopened = primary(&path, &RECENT_COLUMN_FAMILIES);
    assert_eq!(rows(&pool, &path, "uniform_orders"), before);
    reopened.drop_cf("uniform_orders")?;
    reopened.create_cf("uniform_orders", &Options::default())?;
    reopened.put_cf(
        reopened.cf_handle("uniform_orders").unwrap(),
        b"key",
        b"new",
    )?;
    assert_eq!(
        rows(&pool, &path, "uniform_orders"),
        BTreeMap::from([(b"key".to_vec(), b"new".to_vec())])
    );
    assert_eq!(pool.opens.load(Ordering::Relaxed), 3);
    Ok(())
}

/// Keep all primaries live and all writes in their WAL. Run once per mode in
/// a fresh process with CTA_BENCH_WAL=plain or CTA_BENCH_WAL=packed.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "27 live unflushed synthetic databases, run separately"]
fn monitor_wal_benchmark() -> Result<()> {
    use crate::monitor::RECENT_COLUMN_FAMILIES;
    use sha2::{Digest, Sha256};
    let mode = std::env::var("CTA_BENCH_WAL").unwrap_or_else(|_| "packed".into());
    assert!(matches!(mode.as_str(), "plain" | "packed"));
    let tmp = tempfile::tempdir()?;
    let mut pool = ReaderPool::monitor(&tmp.path().join("scratch"), &[])?;
    pool.pack_monitor_wal = mode == "packed";
    let families = RECENT_COLUMN_FAMILIES.map(str::to_owned);
    let mut primaries = Vec::new();
    for i in 0..27 {
        let path = tmp.path().join(i.to_string());
        let db = primary(&path, &RECENT_COLUMN_FAMILIES);
        for (j, count) in [32000, 48000, 32000, 1200, 500].into_iter().enumerate() {
            let cf = db.cf_handle(&families[j]).unwrap();
            let mut batch = rocksdb::WriteBatch::default();
            for k in 0..count {
                let ts = 1_798_000_000_000_000_i64 + i * 100000000 + k * 1000;
                let mut v = Vec::new();
                for t in [ts, ts - k % 413, ts - k % 5311] {
                    v.extend_from_slice(&t.to_le_bytes());
                }
                v.extend_from_slice(b"BTCUSDT");
                v.extend_from_slice(&(ts * 173).to_le_bytes());
                v.extend_from_slice(&(ts * 271).to_le_bytes());
                v.extend_from_slice(&(1000. + (k % 97) as f64 / 10.).to_le_bytes());
                v.extend_from_slice(&(0.01 + (k % 31) as f64 / 100.).to_le_bytes());
                v.extend_from_slice(b"\x01\x01\x01FILLED");
                if j == 0 {
                    v.extend_from_slice(format!(r#"paced_exec:[["batch_exec:alpha",{ts},22,22],["batch_exec:beta",{ts},24,24]]"#).as_bytes());
                    v.extend_from_slice(
                        format!(
                            r#"{{"ts":{ts},"symbol":"BTCUSDT","bid":{},"ask":{},"qty":{}}}"#,
                            ts % 271,
                            ts % 271 + 1,
                            k % 1000
                        )
                        .as_bytes(),
                    );
                }
                batch.put_cf(cf, format!("{ts:020}"), v);
            }
            db.write(batch)?;
        }
        primaries.push((path, db));
    }
    // Release free fixture-build pages before taking both measurements.
    let anon = || {
        #[cfg(target_env = "gnu")]
        unsafe {
            libc::malloc_trim(0);
        }
        crate::analysis::test_anon_kib() as i64
    };
    let before = anon();
    for round in 0..6 {
        let mut bytes = 0;
        let mut hash = Sha256::new();
        let start = Instant::now();
        for (i, (path, db)) in primaries.iter().enumerate() {
            db.put_cf(
                db.cf_handle(&families[0]).unwrap(),
                format!("{:020}", 1_799_000_000_000_000_i64 + round),
                [i as u8; 128],
            )?;
            pool.read(path, &families, |reader| {
                let stats = rocksdb::perf::get_memory_usage_stats(Some(&[reader]), None)?;
                bytes += stats.mem_table_total;
                let latest = crate::rocks_source::latest_column_families(
                    reader,
                    &RECENT_COLUMN_FAMILIES,
                    2000,
                )?;
                for items in latest.values() {
                    for item in items {
                        hash.update(&item.key);
                        hash.update(&item.value);
                    }
                }
                Ok(())
            })?;
        }
        let ms = start.elapsed().as_millis();
        eprintln!(
            "mode={mode} round={round} elapsed_ms={ms} anon_growth_kib={} memtable_kib={} sha256={:x}",
            anon() - before,
            bytes / 1024,
            hash.finalize()
        );
    }
    assert_eq!(pool.opens.load(Ordering::Relaxed), 27);
    Ok(())
}

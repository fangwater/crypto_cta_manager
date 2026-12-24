use super::*;
use crate::order_config::TargetPosition;
use crate::position_archive::cold::manager::Settings as ColdSettings;
use crate::viz_snapshot::{FactualPosition, SourceFactualPositions};
use std::io::Write;

const DAY: i64 = 86_400_000_000;
const NOW: i64 = 100 * DAY;
const SECOND: i64 = 1_000_000;

fn strategy(name: &str, qty: f64, at: i64) -> PositionStrategy {
    PositionStrategy {
        strategy_name: name.into(),
        targets: BTreeMap::from([("BTCUSDT".into(), TargetPosition::new(qty, 0).unwrap())]),
        symbol_order_strategy_overrides: BTreeMap::new(),
        paced_twap_minutes: None,
        updated_at_us: at,
    }
}

fn account(shares: f64) -> ArchivedPublishedAccount {
    let mut account = published_account("binance_exec_trade03", "rbf_big", shares);
    account.theoretical_fee_rate = Some(0.0001);
    account.taker_fee_rate = Some(0.0003);
    account
}

fn factual(qty: f64) -> Vec<SourceFactualPositions> {
    vec![SourceFactualPositions {
        source_id: "binance_exec_trade03".into(),
        snapshot_ts_ms: 1,
        position_ready: true,
        positions: BTreeMap::from([(
            "BTCUSDT".into(),
            FactualPosition {
                symbol: "BTCUSDT".into(),
                qty,
                usdt: Some(qty * 100.0),
            },
        )]),
    }]
}

fn open(root: &Path, rewrite: bool) -> PositionArchive {
    let settings = ColdSettings {
        root: root.join("cold"),
        min_free_bytes: 0,
        history_rewrite: rewrite.then(|| Settings {
            manifest_dir: root.join("manifests"),
            max_records: 7,
            ..Default::default()
        }),
        ..Default::default()
    };
    PositionArchive::open_with_cold(ManagerDb::open(&root.join("hot")).unwrap(), Some(settings))
        .unwrap()
}

/// Legacy history: inline accounts, one record every three seconds per strategy.
fn legacy_history(archive: &PositionArchive) -> Vec<PositionUpdateMsg> {
    let targets = archive.db.db().cf_handle(POSITION_UPDATES_CF).unwrap();
    let mut written = Vec::new();
    // rbf_big: 0.1 repeated, changes to 0.2, repeated past one heartbeat.
    // rbf_top: always unchanged. Both interleave like live publication.
    let start = NOW - 2 * DAY;
    for i in 0..140 {
        let at = start + i * 3 * SECOND;
        let qty = if i < 20 { 0.1 } else { 0.2 };
        for (name, q, shares) in [("rbf_big", qty, 120.0), ("rbf_top", 0.5, 80.0)] {
            let at = at + if name == "rbf_top" { 1 } else { 0 };
            let message = archive
                .append(
                    at,
                    &strategy(name, q, at),
                    factual(q),
                    vec![account(shares)],
                )
                .unwrap();
            // Rewrite the hot record into the pre-account-set inline form.
            archive
                .db
                .db()
                .put_cf(
                    &targets,
                    manager_db::encode_seq_key(at, 0).unwrap(),
                    codec::encode_targets(&message).unwrap(),
                )
                .unwrap();
            written.push(message);
        }
    }
    archive.storage.clear_cache();
    written
}

fn typed(messages: &[PositionUpdateMsg]) -> Vec<Vec<u8>> {
    messages.iter().map(|m| codec::encode(m).unwrap()).collect()
}

#[test]
fn rewrite_keeps_changes_and_heartbeats_and_restores_every_removed_record() {
    let temp = tempfile::tempdir().unwrap();
    let all = {
        let archive = open(temp.path(), false);
        legacy_history(&archive)
    };
    let archive = open(temp.path(), true);
    // Each strategy's distinct consecutive target sequence (theory's deltas).
    let distinct = |archive: &PositionArchive| {
        let mut out = BTreeMap::<String, Vec<f64>>::new();
        archive
            .visit_target_updates_through(NOW, |m| {
                let q = m.strategy.targets["BTCUSDT"].qty;
                let seq = out.entry(m.strategy.strategy_name).or_default();
                if seq.last() != Some(&q) {
                    seq.push(q);
                }
                Ok(())
            })
            .unwrap();
        out
    };
    let deltas = distinct(&archive);
    let mut batches = 0;
    loop {
        let progress = archive.rewrite_history_once(NOW).unwrap().unwrap();
        batches += 1;
        archive.compact_rewritten_history().unwrap();
        if progress.completed {
            break;
        }
        assert!(batches < 1000);
    }
    let progress = archive.history_rewrite_status().unwrap().unwrap();
    // Heartbeat: one record per 300 s per unchanged run; 140 * 3 s = 420 s.
    let kept = archive.scan_from(1).unwrap();
    let kept_at = |name: &str| {
        kept.iter()
            .filter(|m| m.strategy.strategy_name == name)
            .map(|m| m.received_at_us - (NOW - 2 * DAY))
            .collect::<Vec<_>>()
    };
    assert_eq!(kept_at("rbf_big"), vec![0, 60 * SECOND, 360 * SECOND]);
    assert_eq!(kept_at("rbf_top"), vec![1, 300 * SECOND + 1]);
    assert_eq!(progress.removed_records as usize, all.len() - kept.len());
    assert_eq!(progress.converted_records as usize, kept.len());
    assert!(
        progress.compacted_before > (NOW - 2 * DAY + 417 * SECOND + 1, 0),
        "{progress:?}"
    );
    // Every kept record keeps its exact content, now with an account set.
    let by_key = |m: &PositionUpdateMsg| {
        all.iter()
            .find(|o| (o.received_at_us, o.seq) == (m.received_at_us, m.seq))
            .unwrap()
            .clone()
    };
    assert_eq!(
        typed(&kept),
        typed(&kept.iter().map(by_key).collect::<Vec<_>>())
    );
    {
        let targets = archive.db.db().cf_handle(POSITION_UPDATES_CF).unwrap();
        for m in &kept {
            let raw = archive
                .db
                .db()
                .get_cf(
                    &targets,
                    manager_db::encode_seq_key(m.received_at_us, 0).unwrap(),
                )
                .unwrap()
                .unwrap();
            assert!(
                !codec::pb::Record::decode(raw.as_slice())
                    .unwrap()
                    .account_set
                    .is_empty()
            );
        }
    }
    // Theory sees the same distinct target sequence.
    assert_eq!(distinct(&archive), deltas);
    // A completed rewrite does nothing further and lets cold archival resume.
    assert!(archive.rewrite_history_once(NOW).unwrap().is_none());
    assert!(!active(&archive.db).unwrap());

    // Offline restore reproduces the original history exactly, idempotently.
    let manifest = progress.manifest.clone();
    assert_eq!(
        read_manifest(&manifest).unwrap().len(),
        progress.removed_records as usize
    );
    drop(archive);
    let db = ManagerDb::open(&temp.path().join("hot")).unwrap();
    let report = restore(db.clone(), &manifest).unwrap();
    assert_eq!(report.restored, progress.removed_records);
    assert_eq!(report.kept_missing, 0);
    let again = restore(db.clone(), &manifest).unwrap();
    assert_eq!(again.already_present, progress.removed_records);
    let archive = PositionArchive::open(db).unwrap();
    assert_eq!(typed(&archive.scan_from(1).unwrap()), typed(&all));
}

#[test]
fn an_uncommitted_manifest_tail_is_discarded_and_cold_waits_for_the_rewrite() {
    let temp = tempfile::tempdir().unwrap();
    let all = {
        let archive = open(temp.path(), false);
        legacy_history(&archive)
    };
    let archive = open(temp.path(), true);
    let first = archive.rewrite_history_once(NOW).unwrap().unwrap();
    assert!(!first.completed && active(&archive.db).unwrap());
    // Oldest records are expired, but cold archival waits for the rewrite.
    assert!(archive.archive_cold_once(NOW + 40 * DAY).unwrap().is_none());
    // A crash after a manifest append but before the batch commit.
    let committed = std::fs::metadata(&first.manifest).unwrap().len();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&first.manifest)
        .unwrap();
    file.write_all(b"partial batch").unwrap();
    drop(file);
    loop {
        if archive
            .rewrite_history_once(NOW)
            .unwrap()
            .unwrap()
            .completed
        {
            break;
        }
    }
    let progress = archive.history_rewrite_status().unwrap().unwrap();
    assert!(std::fs::metadata(&progress.manifest).unwrap().len() >= committed);
    let removed = read_manifest(&progress.manifest).unwrap();
    assert_eq!(removed.len() as u64, progress.removed_records);
    let mut keys = removed.iter().map(|r| r.key).collect::<Vec<_>>();
    keys.dedup();
    assert_eq!(keys.len(), removed.len());
    assert_eq!(
        archive.scan_from(1).unwrap().len() + removed.len(),
        all.len()
    );
}

#[test]
fn records_newer_than_the_settled_window_wait_for_a_later_pass() {
    let temp = tempfile::tempdir().unwrap();
    {
        let archive = open(temp.path(), false);
        legacy_history(&archive);
    }
    let archive = open(temp.path(), true);
    // At this clock only the first 60 s of history is settled.
    let early = NOW - 2 * DAY + 60 * SECOND + SETTLED_US;
    let mut progress = archive.rewrite_history_once(early).unwrap().unwrap();
    while let Some(next) = archive.rewrite_history_once(early).unwrap() {
        progress = next;
    }
    assert!(!progress.completed);
    assert!(progress.cursor.unwrap().0 <= NOW - 2 * DAY + 60 * SECOND);
    loop {
        if archive
            .rewrite_history_once(NOW)
            .unwrap()
            .unwrap()
            .completed
        {
            break;
        }
    }
}

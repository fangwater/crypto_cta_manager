//! Day-local account parameter sets and unchanged-publication heartbeats.
use super::*;
use crate::order_config::TargetPosition;
use crate::target_proxy::{MatchedContract, TargetProjection};
use prost::Message;
use tempfile::TempDir;

const DAY: i64 = 86_400_000_000;
// 2026-12-21 08:00 Asia/Shanghai, well inside one Shanghai day.
const T0: i64 = 1_797_811_200_000_000;

fn strategy(qty: f64, updated_at_us: i64) -> PositionStrategy {
    PositionStrategy {
        strategy_name: "CTA_SK".into(),
        targets: BTreeMap::from([
            ("BTCUSDT".into(), TargetPosition::new(qty, 1).unwrap()),
            ("ETHUSDT".into(), TargetPosition::new(-2.5, 0).unwrap()),
        ]),
        symbol_order_strategy_overrides: BTreeMap::from([("BTCUSDT".into(), "maker".into())]),
        paced_twap_minutes: None,
        updated_at_us,
    }
}

/// An OKX target-proxy account projected exactly like target_proxy::project.
fn proxy(strategy: &PositionStrategy, shares: f64, fetched_at_us: i64) -> ArchivedPublishedAccount {
    let matched = BTreeMap::from([
        (
            "BTCUSDT".to_string(),
            MatchedContract {
                symbol: "BTC-USDT-SWAP".into(),
                source_contract_multiplier: 1.0,
                target_contract_multiplier: 0.01,
                quantity_multiplier: 1.0 / 0.01,
            },
        ),
        (
            "ETHUSDT".to_string(),
            MatchedContract {
                symbol: "ETH-USDT-SWAP".into(),
                source_contract_multiplier: 1.0,
                target_contract_multiplier: 0.1,
                quantity_multiplier: 1.0 / 0.1,
            },
        ),
    ]);
    let targets = matched
        .iter()
        .map(|(input, m)| {
            let t = strategy.targets[input];
            (
                m.symbol.clone(),
                TargetPosition {
                    qty: t.qty * m.quantity_multiplier * shares,
                    ..t
                },
            )
        })
        .collect();
    let mut account = published_account("okex_exec_lxy03_18", "CTA_SK", shares);
    account.target_projection = Some(TargetProjection {
        rules_fetched_at_us: fetched_at_us,
        targets,
        matched,
        filtered: BTreeMap::from([("XAUUSDT".into(), "absent from OKX".into())]),
    });
    account.theoretical_fee_rate = Some(0.0002);
    account.taker_fee_rate = Some(0.0005);
    account
}

fn binance(shares: f64) -> ArchivedPublishedAccount {
    let mut account = published_account("binance_exec_trade03", "CTA_SK", shares);
    account.theoretical_fee_rate = Some(0.0001);
    account.theoretical_fee_rates_by_quote = BTreeMap::from([("USDC".into(), 0.0)]);
    account.taker_fee_rate = Some(0.0003);
    account
}

fn sets(db: &ManagerDb) -> usize {
    let cf = db.db().cf_handle(storage::ACCOUNT_SETS_CF).unwrap();
    db.db().iterator_cf(&cf, IteratorMode::Start).count()
}

fn stored(db: &ManagerDb, m: &PositionUpdateMsg) -> codec::pb::Record {
    let cf = db.db().cf_handle(POSITION_UPDATES_CF).unwrap();
    let key = manager_db::encode_seq_key(m.received_at_us, m.seq).unwrap();
    codec::pb::Record::decode(db.db().get_cf(&cf, key).unwrap().unwrap().as_slice()).unwrap()
}

fn exact(a: &[PositionUpdateMsg], b: &[PositionUpdateMsg]) {
    assert_eq!(a.len(), b.len());
    for (a, b) in a.iter().zip(b) {
        assert_eq!(
            codec::encode(a).unwrap(),
            codec::encode(b).unwrap(),
            "decoded history must be bit-exact"
        );
    }
}

#[test]
fn account_parameters_are_stored_once_per_day_and_exports_stay_self_contained() {
    let dir = TempDir::new().unwrap();
    let db = ManagerDb::open(dir.path()).unwrap();
    let archive = PositionArchive::open(db.clone()).unwrap();
    let mut expected = Vec::new();
    for (i, qty) in [0.3, 0.7, -0.1].into_iter().enumerate() {
        let at = T0 + i as i64 * 3_000_000;
        let s = strategy(qty, at);
        let accounts = vec![binance(120.0), proxy(&s, 1.5, at - 1_000)];
        expected.push(archive.append(at, &s, vec![], accounts).unwrap());
    }
    // Three publications share one parameter set; the records only refer to it.
    assert_eq!(sets(&db), 1);
    for m in &expected {
        let r = stored(&db, m);
        assert!(r.accounts.is_empty() && r.account_set.len() == 32);
        assert_eq!(r.account_states.len(), 2);
        assert!(
            r.account_states
                .iter()
                .all(|s| !s.explicit && s.targets.is_empty())
        );
        assert_eq!(r.account_states[1].fetched_at_us, m.received_at_us - 1_000);
    }
    // A projection that the frozen formula does not reproduce is kept explicitly.
    let at = T0 + 10_000_000;
    let s = strategy(0.9, at);
    let mut odd = proxy(&s, 1.5, at);
    odd.target_projection
        .as_mut()
        .unwrap()
        .targets
        .get_mut("BTC-USDT-SWAP")
        .unwrap()
        .qty = 135.00000000000003;
    expected.push(
        archive
            .append(at, &s, vec![], vec![binance(120.0), odd])
            .unwrap(),
    );
    let r = stored(&db, expected.last().unwrap());
    assert!(r.account_states[1].explicit && r.account_states[1].targets.len() == 2);
    assert_eq!(sets(&db), 1);
    // Changed parameters and a new Shanghai day both get their own set.
    let s = strategy(0.9, at + 1);
    let accounts = vec![binance(150.0), proxy(&s, 1.5, at)];
    expected.push(archive.append(at + 1, &s, vec![], accounts).unwrap());
    assert_eq!(sets(&db), 2);
    let next = T0 + DAY;
    let s = strategy(0.9, next);
    let accounts = vec![binance(150.0), proxy(&s, 1.5, next)];
    expected.push(archive.append(next, &s, vec![], accounts).unwrap());
    assert_eq!(sets(&db), 3);

    exact(&archive.scan_from(1).unwrap(), &expected);
    let mut theory = Vec::new();
    archive
        .visit_target_updates_through(next, |m| {
            theory.push(m);
            Ok(())
        })
        .unwrap();
    exact(&theory, &expected);
    // Exports and cold segments resolve and inline the accounts.
    let mut exported = Vec::new();
    archive
        .visit_range((1, 0), (next + 1, 0), |_, value| {
            let r = codec::pb::Record::decode(value).unwrap();
            assert!(r.account_set.is_empty() && r.account_states.is_empty());
            exported.push(codec::decode(value).unwrap());
            Ok(true)
        })
        .unwrap();
    exact(&exported, &expected);
    // Reopen with cold caches: every reference resolves from storage.
    drop(archive);
    drop(db);
    let archive = PositionArchive::open(ManagerDb::open(dir.path()).unwrap()).unwrap();
    exact(&archive.scan_from(1).unwrap(), &expected);

    // Prefix reclamation removes the retired day's sets with its records.
    let mut batch = rocksdb::WriteBatch::default();
    storage::Storage::delete_prefix(&archive.db, &mut batch, (1, 0), (next, 0)).unwrap();
    archive.db.db().write(batch).unwrap();
    assert_eq!(sets(&archive.db), 1);
    archive.storage.clear_cache();
    exact(
        &archive.scan_from(1).unwrap(),
        &expected[expected.len() - 1..],
    );
}

#[test]
fn a_missing_or_corrupt_account_set_fails_closed() {
    let dir = TempDir::new().unwrap();
    let db = ManagerDb::open(dir.path()).unwrap();
    let archive = PositionArchive::open(db.clone()).unwrap();
    let s = strategy(0.3, T0);
    archive.append(T0, &s, vec![], vec![binance(1.0)]).unwrap();
    let cf = db.db().cf_handle(storage::ACCOUNT_SETS_CF).unwrap();
    let (key, value) = db
        .db()
        .iterator_cf(&cf, IteratorMode::Start)
        .next()
        .unwrap()
        .unwrap();
    let mut corrupt = value.to_vec();
    *corrupt.last_mut().unwrap() ^= 1;
    db.db().put_cf(&cf, &key, &corrupt).unwrap();
    archive.storage.clear_cache();
    assert!(archive.scan_from(1).is_err());
    db.db().delete_cf(&cf, &key).unwrap();
    assert!(archive.scan_from(1).is_err());
}

#[test]
fn unchanged_publications_are_archived_once_per_heartbeat() {
    let dir = TempDir::new().unwrap();
    let db = ManagerDb::open(dir.path()).unwrap();
    let archive = PositionArchive::open(db.clone()).unwrap();
    let publish = |qty: f64, at: i64, shares: f64, fetched: i64| {
        let s = strategy(qty, at);
        let accounts = vec![binance(shares), proxy(&s, 1.5, fetched)];
        archive
            .append_publication(&s, 7, accounts)
            .unwrap()
            .is_some()
    };
    assert!(publish(0.3, T0, 120.0, T0));
    // Repeats, including a newer market-rule fetch time, are not archived.
    assert!(!publish(0.3, T0 + 3_000_000, 120.0, T0));
    assert!(!publish(0.3, T0 + 6_000_000, 120.0, T0 + 60_000_000));
    // Any target or account parameter change is archived immediately.
    assert!(publish(0.4, T0 + 9_000_000, 120.0, T0));
    assert!(!publish(0.4, T0 + 12_000_000, 120.0, T0));
    assert!(publish(0.4, T0 + 15_000_000, 150.0, T0));
    // An unchanged strategy keeps one heartbeat per interval.
    let heartbeat = T0 + 15_000_000 + UNCHANGED_TARGET_HEARTBEAT_US;
    assert!(!publish(0.4, heartbeat - 1, 150.0, T0));
    assert!(publish(0.4, heartbeat, 150.0, T0));
    assert!(!publish(0.4, heartbeat + 3_000_000, 150.0, T0));
    let archived = archive.scan_from(1).unwrap();
    assert_eq!(
        archived
            .iter()
            .map(|m| m.received_at_us)
            .collect::<Vec<_>>(),
        vec![T0, T0 + 9_000_000, T0 + 15_000_000, heartbeat]
    );
    // Restart recovery follows the newest accepted version, archived or not.
    assert_eq!(
        archive
            .current_target("CTA_SK", 7)
            .unwrap()
            .unwrap()
            .updated_at_us,
        heartbeat + 3_000_000
    );
    // A restarted owner archives the first publication it sees.
    drop(archive);
    drop(db);
    let archive = PositionArchive::open(ManagerDb::open(dir.path()).unwrap()).unwrap();
    let s = strategy(0.4, heartbeat + 6_000_000);
    let accounts = vec![binance(150.0), proxy(&s, 1.5, T0)];
    assert!(
        archive
            .append_publication(&s, 7, accounts)
            .unwrap()
            .is_some()
    );
}

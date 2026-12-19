//! Manager-vs-Exec ledger drift: Manager's account/strategy FIFO quantities
//! (built only from `uniform_orders` fills) against the Exec Viz account
//! position and per-strategy ledgers.
//!
//! A symbol is compared only while every Exec row of it is settled (execution
//! complete, no live order quantity) and Manager's fill history was scanned
//! after the monitor first saw those settled Exec quantities. Unavailable or
//! unsettled evidence keeps an existing drift unchanged instead of recovering.
use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};

use super::{MonitorIssue, issue, position_snapshot_fresh, seconds_to_us};
use crate::config::{MonitorConfig, SourceConfig};
use crate::manager_ledger::{ManagerLedgerSnapshot, ManagerSourceLedger};
use crate::nav::is_cta_strategy;
use crate::viz_snapshot::{ExecStateRowSnapshot, ExecStateSnapshot};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ItemKey {
    Account(String),
    Strategy(String, String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Drift {
    manager_qty: f64,
    exec_qty: f64,
    usdt: f64,
}

#[derive(Debug, Clone)]
struct DriftItem {
    first_seen_us: i64,
    checked_at_us: i64,
    history_through_us: i64,
    drift: Drift,
}

type ExecFingerprint = (Option<f64>, Vec<(String, f64)>);

#[derive(Debug, Default)]
pub(super) struct LedgerDriftTracker {
    /// (source, symbol) -> settled Exec quantities and their first observation.
    settled: HashMap<(String, String), (ExecFingerprint, i64)>,
    items: HashMap<String, BTreeMap<ItemKey, DriftItem>>,
}

/// Read the cta_web handoff file. A missing, unreadable or stale file yields
/// no ledger (every source holds its drift state) and one Manager issue.
pub(super) fn load_manager_ledger(
    monitor: &MonitorConfig,
    now_us: i64,
) -> (Option<ManagerLedgerSnapshot>, Option<MonitorIssue>) {
    let Some(path) = monitor.manager_ledger_path.as_deref() else {
        return (None, None);
    };
    let grace = monitor.ledger_drift_grace_secs;
    match ManagerLedgerSnapshot::load(path) {
        Err(error) => (
            None,
            Some(
                MonitorIssue::new(
                    "ledger",
                    "snapshot",
                    "manager",
                    format!("Manager 仓位账本文件不可用，无法核对 Manager 与 Exec 仓位: {error:#}"),
                )
                // cta_web writes the file only after its first full refresh.
                .with_initial_delay(grace),
            ),
        ),
        Ok(ledger) if now_us.saturating_sub(ledger.history_through_us) > seconds_to_us(grace) => (
            None,
            Some(MonitorIssue::new(
                "ledger",
                "stale",
                "manager",
                format!(
                    "Manager 仓位账本已超过 {grace} 秒未刷新（成交历史截至 {}），无法核对 Manager 与 Exec 仓位",
                    format_us(ledger.history_through_us)
                ),
            )),
        ),
        Ok(ledger) => (Some(ledger), None),
    }
}

impl LedgerDriftTracker {
    pub(super) fn observe(
        &mut self,
        source: &SourceConfig,
        monitor: &MonitorConfig,
        snapshot: Option<&ExecStateSnapshot>,
        ledger: Option<&ManagerLedgerSnapshot>,
        now_us: i64,
    ) -> Vec<MonitorIssue> {
        let snapshot = snapshot.filter(|snapshot| {
            snapshot.source_id == source.id
                && snapshot.position_ready
                && position_snapshot_fresh(snapshot, monitor, now_us)
        });
        let manager = ledger
            .and_then(|ledger| Some((ledger.sources.get(&source.id)?, ledger.history_through_us)));
        if let (Some(snapshot), Some((manager, history_through_us))) = (snapshot, manager) {
            self.evaluate(
                source,
                monitor,
                snapshot,
                manager,
                history_through_us,
                now_us,
            );
        }
        self.issues(source, monitor, now_us)
    }

    fn evaluate(
        &mut self,
        source: &SourceConfig,
        monitor: &MonitorConfig,
        snapshot: &ExecStateSnapshot,
        manager: &ManagerSourceLedger,
        history_through_us: i64,
        now_us: i64,
    ) {
        let observed_us = snapshot.snapshot_ts_ms.saturating_mul(1_000);
        let mut rows_by_symbol = BTreeMap::<&str, Vec<&ExecStateRowSnapshot>>::new();
        for row in &snapshot.rows {
            rows_by_symbol
                .entry(row.symbol.as_str())
                .or_default()
                .push(row);
        }
        self.settled.retain(|(id, symbol), _| {
            id != &source.id || rows_by_symbol.contains_key(symbol.as_str())
        });

        let mut observed = BTreeMap::<ItemKey, Option<Drift>>::new();
        for (symbol, rows) in &rows_by_symbol {
            let settled_key = (source.id.clone(), symbol.to_string());
            let settled = rows.iter().all(|row| {
                row.execution_complete
                    && row.live_order_qty.unwrap_or(0.0).abs() <= monitor.position_tolerance
            });
            if !settled {
                self.settled.remove(&settled_key);
                continue;
            }
            let account_qty = rows.iter().find_map(|row| row.account_position_qty);
            let mut exec_strategies = BTreeMap::<&str, f64>::new();
            for row in rows {
                if let Some(qty) = row.current_qty
                    && is_cta_strategy(&row.strategy_name)
                {
                    *exec_strategies
                        .entry(row.strategy_name.as_str())
                        .or_default() += qty;
                }
            }
            let fingerprint: ExecFingerprint = (
                account_qty,
                exec_strategies
                    .iter()
                    .map(|(name, qty)| (name.to_string(), *qty))
                    .collect(),
            );
            let since = match self.settled.get(&settled_key) {
                Some((previous, since)) if *previous == fingerprint => *since,
                _ => {
                    self.settled.insert(settled_key, (fingerprint, observed_us));
                    observed_us
                }
            };
            // Fills behind these Exec quantities happened before `since`;
            // Manager must have scanned its history after that.
            let price = implied_price(rows).or_else(|| manager.accounts.get(*symbol)?.mark);
            let Some(price) = price.filter(|_| history_through_us >= since) else {
                continue;
            };
            let drift = |manager_qty: f64, exec_qty: f64| {
                let usdt = (manager_qty - exec_qty).abs() * price;
                (usdt > monitor.ledger_drift_usdt).then_some(Drift {
                    manager_qty,
                    exec_qty,
                    usdt,
                })
            };
            if let Some(exec_qty) = account_qty {
                let manager_qty = manager.accounts.get(*symbol).map_or(0.0, |q| q.qty);
                observed.insert(
                    ItemKey::Account(symbol.to_string()),
                    drift(manager_qty, exec_qty),
                );
            }
            if let Some(strategies) = &manager.strategies {
                let names = exec_strategies
                    .keys()
                    .map(|name| name.to_string())
                    .chain(
                        strategies
                            .iter()
                            .filter(|(_, symbols)| symbols.contains_key(*symbol))
                            .map(|(name, _)| name.clone()),
                    )
                    .collect::<BTreeSet<_>>();
                for name in names {
                    let manager_qty = strategies
                        .get(&name)
                        .and_then(|symbols| symbols.get(*symbol))
                        .copied()
                        .unwrap_or(0.0);
                    // Exec omits idle rows; a missing settled row is flat.
                    let exec_qty = exec_strategies.get(name.as_str()).copied().unwrap_or(0.0);
                    observed.insert(
                        ItemKey::Strategy(name, symbol.to_string()),
                        drift(manager_qty, exec_qty),
                    );
                }
            }
        }

        let items = self.items.entry(source.id.clone()).or_default();
        // Only an actual comparison below threshold proves recovery. Missing
        // symbols or a temporarily absent strategy ledger are not flat evidence.
        items.retain(|key, _| !matches!(observed.get(key), Some(None)));
        for (key, drift) in observed {
            if let Some(drift) = drift {
                items
                    .entry(key)
                    .and_modify(|item| {
                        item.drift = drift;
                        item.checked_at_us = now_us;
                        item.history_through_us = history_through_us;
                    })
                    .or_insert(DriftItem {
                        first_seen_us: now_us,
                        checked_at_us: now_us,
                        history_through_us,
                        drift,
                    });
            }
        }
    }

    fn issues(
        &self,
        source: &SourceConfig,
        monitor: &MonitorConfig,
        now_us: i64,
    ) -> Vec<MonitorIssue> {
        let Some(items) = self.items.get(&source.id) else {
            return Vec::new();
        };
        let grace_us = seconds_to_us(monitor.ledger_drift_grace_secs);
        let due = items
            .iter()
            .filter(|(_, item)| now_us.saturating_sub(item.first_seen_us) >= grace_us)
            .collect::<Vec<_>>();
        let mut issues = Vec::new();
        for (scope, title, account) in [
            ("account-drift", "账户", true),
            ("strategy-drift", "策略", false),
        ] {
            let mut selected = due
                .iter()
                .filter(|(key, _)| matches!(key, ItemKey::Account(_)) == account)
                .collect::<Vec<_>>();
            if selected.is_empty() {
                continue;
            }
            selected.sort_by(|left, right| {
                (right.1.checked_at_us == now_us)
                    .cmp(&(left.1.checked_at_us == now_us))
                    .then_with(|| right.1.drift.usdt.total_cmp(&left.1.drift.usdt))
            });
            let latest = selected[0].1;
            let first_seen = selected
                .iter()
                .map(|(_, item)| item.first_seen_us)
                .min()
                .unwrap_or(now_us);
            let mut details = selected
                .iter()
                .take(5)
                .map(|(key, item)| {
                    let label = match key {
                        ItemKey::Account(symbol) => symbol.clone(),
                        ItemKey::Strategy(strategy, symbol) => format!("{strategy}×{symbol}"),
                    };
                    let Drift {
                        manager_qty,
                        exec_qty,
                        usdt,
                    } = item.drift;
                    let check = if item.checked_at_us == now_us {
                        String::new()
                    } else {
                        format!("（待复核，上次可比 {}）", format_us(item.checked_at_us))
                    };
                    format!(
                        "{label} Manager={manager_qty:.8} Exec={exec_qty:.8} 差额={:.8} ≈{usdt:.2} USDT{check}",
                        manager_qty - exec_qty
                    )
                })
                .collect::<Vec<_>>()
                .join("；");
            if selected.len() > 5 {
                details.push_str(&format!(" 等共 {} 项", selected.len()));
            }
            let mut alert = issue(
                "ledger",
                scope,
                source,
                format!(
                    "Manager 与 Exec {title}仓位差异尚未解除（>{:.0} USDT，超过 {} 秒，首次发现 {}）：{details}",
                    monitor.ledger_drift_usdt,
                    monitor.ledger_drift_grace_secs,
                    format_us(first_seen)
                ),
            );
            alert.awaiting_recheck = latest.checked_at_us != now_us;
            alert.notification_value = Some(latest.history_through_us.to_string());
            issues.push(alert);
        }
        issues
    }
}

fn implied_price(rows: &[&ExecStateRowSnapshot]) -> Option<f64> {
    let (usdt, qty) = rows
        .iter()
        .filter_map(|row| Some((row.current_usdt?.abs(), row.current_qty?.abs())))
        .fold((0.0, 0.0), |(usdt, qty), (u, q)| (usdt + u, qty + q));
    (qty > f64::EPSILON && usdt > 0.0).then(|| usdt / qty)
}

fn format_us(ts_us: i64) -> String {
    DateTime::<Utc>::from_timestamp_micros(ts_us)
        .map(|time| time.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| ts_us.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager_ledger::{LedgerQuantity, SCHEMA_VERSION};

    const S: i64 = 1_000_000;
    const T0: i64 = 1_800_000_000 * S;

    fn source() -> SourceConfig {
        super::super::tests::test_source("binance-futures")
    }

    fn monitor() -> MonitorConfig {
        MonitorConfig {
            ledger_drift_usdt: 200.0,
            ledger_drift_grace_secs: 900,
            ..MonitorConfig::default()
        }
    }

    fn row(strategy: &str, qty: f64, account: f64, settled: bool) -> ExecStateRowSnapshot {
        ExecStateRowSnapshot {
            strategy_name: strategy.into(),
            symbol: "BTCUSDT".into(),
            position_allocated: Some(true),
            source_updated_at_ms: 0,
            current_qty: Some(qty),
            current_usdt: Some(qty * 100_000.0),
            target_qty: Some(qty),
            pending_qty: Some(0.0),
            live_order_qty: Some(if settled { 0.0 } else { 0.01 }),
            paced_twap: false,
            delta_usdt: None,
            remaining_batches: 0,
            estimated_completion_ts_ms: 0,
            execution_complete: settled,
            completion_reason: String::new(),
            account_position_qty: Some(account),
        }
    }

    fn viz(now_us: i64, rows: Vec<ExecStateRowSnapshot>) -> ExecStateSnapshot {
        ExecStateSnapshot {
            source_id: "src".into(),
            snapshot_ts_ms: now_us / 1_000,
            position_ready: true,
            rows,
        }
    }

    fn manager(through_us: i64, account: f64, trade04: f64) -> ManagerLedgerSnapshot {
        ManagerLedgerSnapshot {
            schema_version: SCHEMA_VERSION,
            generated_at_us: through_us,
            history_through_us: through_us,
            sources: BTreeMap::from([(
                "src".into(),
                ManagerSourceLedger {
                    accounts: BTreeMap::from([(
                        "BTCUSDT".into(),
                        LedgerQuantity {
                            qty: account,
                            mark: Some(100_000.0),
                        },
                    )]),
                    strategies: Some(BTreeMap::from([(
                        "trade04".into(),
                        BTreeMap::from([("BTCUSDT".into(), trade04)]),
                    )])),
                },
            )]),
        }
    }

    fn keys(issues: &[MonitorIssue]) -> Vec<&str> {
        issues.iter().map(|issue| issue.key.as_str()).collect()
    }

    #[test]
    fn settled_drift_alerts_only_after_grace_and_recovers_when_equal() {
        let (source, monitor) = (source(), monitor());
        let mut tracker = LedgerDriftTracker::default();
        // Exec reallocated trade04 to the exchange position (1.0 BTC); Manager
        // missed 0.72 BTC of fills that never reached uniform_orders.
        let exec_rows = || vec![row("trade04", 1.0, 1.0, true)];
        let mut now = T0;
        let ledger = manager(T0 + S, 0.28, 0.28);
        assert!(
            tracker
                .observe(
                    &source,
                    &monitor,
                    Some(&viz(now, exec_rows())),
                    Some(&ledger),
                    now
                )
                .is_empty()
        );
        now += 899 * S;
        let ledger = manager(now - S, 0.28, 0.28);
        assert!(
            tracker
                .observe(
                    &source,
                    &monitor,
                    Some(&viz(now, exec_rows())),
                    Some(&ledger),
                    now
                )
                .is_empty()
        );
        now += S;
        let issues = tracker.observe(
            &source,
            &monitor,
            Some(&viz(now, exec_rows())),
            Some(&ledger),
            now,
        );
        assert_eq!(
            keys(&issues),
            ["ledger:account-drift:src", "ledger:strategy-drift:src"]
        );
        assert!(
            issues[0]
                .message
                .contains("BTCUSDT Manager=0.28000000 Exec=1.00000000")
        );
        assert!(issues[0].message.contains("≈72000.00 USDT"));
        assert!(issues[1].message.contains("trade04×BTCUSDT"));

        // An allocation correction aligns Manager; both issues disappear.
        let fixed = manager(now, 1.0, 1.0);
        now += S;
        assert!(
            tracker
                .observe(
                    &source,
                    &monitor,
                    Some(&viz(now, exec_rows())),
                    Some(&fixed),
                    now
                )
                .is_empty()
        );
    }

    #[test]
    fn in_flight_or_unscanned_execution_does_not_start_or_clear_drift() {
        let (source, monitor) = (source(), monitor());
        let mut tracker = LedgerDriftTracker::default();
        let ledger = manager(T0 + 10_000 * S, 0.0, 0.0);
        // A live order on the symbol: not compared at all.
        for step in 0..1_000 {
            let now = T0 + step * S;
            let snapshot = viz(now, vec![row("trade04", 0.5, 0.5, false)]);
            assert!(
                tracker
                    .observe(&source, &monitor, Some(&snapshot), Some(&ledger), now)
                    .is_empty()
            );
        }
        // Settled now, but Manager's history was scanned before Exec settled.
        let now = T0 + 2_000 * S;
        let early = manager(now - 5 * S, 0.0, 0.0);
        let settled = viz(now, vec![row("trade04", 0.5, 0.5, true)]);
        tracker.observe(&source, &monitor, Some(&settled), Some(&early), now);
        let later = now + 1_000 * S;
        assert!(
            tracker
                .observe(&source, &monitor, Some(&settled), Some(&early), later)
                .is_empty()
        );

        // Once caught up the drift starts; unsettled or missing evidence holds it.
        let caught_up = manager(later, 0.0, 0.0);
        let start = later;
        tracker.observe(
            &source,
            &monitor,
            Some(&viz(start, settled.rows.clone())),
            Some(&caught_up),
            start,
        );
        let mid = start + 600 * S;
        let busy = viz(mid, vec![row("trade04", 0.5, 0.5, false)]);
        tracker.observe(&source, &monitor, Some(&busy), Some(&caught_up), mid);
        tracker.observe(&source, &monitor, None, None, mid + S);
        let due = start + 900 * S;
        let issues = tracker.observe(&source, &monitor, None, None, due);
        assert_eq!(
            keys(&issues),
            ["ledger:account-drift:src", "ledger:strategy-drift:src"]
        );
    }

    #[test]
    fn repeat_requires_a_new_comparable_ledger_and_recovery_requires_a_match() {
        use super::super::AlertTracker;
        use std::time::{Duration, Instant};
        let mut drift = LedgerDriftTracker::default();
        let mut alerts = AlertTracker::default();
        let source = source();
        let monitor = monitor();
        let mut sample = |step, rows, ledger: &ManagerLedgerSnapshot| {
            let now = T0 + step * S;
            drift.observe(&source, &monitor, Some(&viz(now, rows)), Some(ledger), now)
        };
        let settled = || vec![row("trade04", 1., 1., true)];
        let bad = manager(T0, 1., 0.);
        assert!(sample(0, settled(), &bad).is_empty());
        let first = sample(900, settled(), &bad);
        let t = Instant::now();
        let sent = alerts.pending(&first, t, 600);
        assert_eq!(sent.len(), 1);
        alerts.mark_sent(&sent, t);
        let later = t + Duration::from_secs(601);
        assert!(
            alerts
                .pending(&sample(1501, settled(), &bad), later, 600)
                .is_empty()
        );
        let busy = sample(1502, vec![row("trade04", 1., 1., false)], &bad);
        assert!(busy[0].message.contains("待复核"));
        assert!(alerts.pending(&busy, later, 600).is_empty());
        let missing = sample(1503, vec![], &bad);
        assert_eq!(keys(&missing), ["ledger:strategy-drift:src"]);
        assert!(alerts.pending(&missing, later, 600).is_empty());
        let fresh = sample(1504, settled(), &manager(T0 + 1504 * S, 1., 0.));
        let repeated = alerts.pending(&fresh, later, 600);
        assert_eq!(repeated.len(), 1);
        assert!(!repeated[0].recovery);
        alerts.mark_sent(&repeated, later);
        let next = sample(1505, settled(), &manager(T0 + 1505 * S, 1., 0.));
        assert!(alerts.pending(&next, later, 600).is_empty());
        let fixed = sample(1506, settled(), &manager(T0 + 1506 * S, 1., 1.));
        let recovered = alerts.pending(&fixed, later, 600);
        assert_eq!(recovered.len(), 1);
        assert!(recovered[0].recovery);
    }

    #[test]
    fn dust_and_strategy_level_scope_are_respected() {
        let (source, monitor) = (source(), monitor());
        let mut tracker = LedgerDriftTracker::default();
        // 0.001 BTC ≈ 100 USDT is below the 200 USDT threshold; another
        // strategy's Exec-only ledger is compared against a flat Manager one.
        let rows = vec![
            row("trade04", 0.5, 0.501, true),
            row("trade13", 0.001, 0.501, true),
            row("system_position_close", 0.3, 0.501, true),
        ];
        let mut ledger = manager(T0, 0.5, 0.5);
        let check = |tracker: &mut LedgerDriftTracker, ledger: &ManagerLedgerSnapshot| {
            tracker.observe(
                &source,
                &monitor,
                Some(&viz(T0, rows.clone())),
                Some(ledger),
                T0,
            );
            tracker.observe(
                &source,
                &monitor,
                Some(&viz(T0 + 900 * S, rows.clone())),
                Some(ledger),
                T0 + 900 * S,
            )
        };
        assert!(check(&mut tracker, &ledger).is_empty());

        // Without a strategy anchor only the account ledger is compared.
        ledger
            .sources
            .get_mut("src")
            .unwrap()
            .accounts
            .get_mut("BTCUSDT")
            .unwrap()
            .qty = 0.1;
        ledger.sources.get_mut("src").unwrap().strategies = None;
        let issues = check(&mut LedgerDriftTracker::default(), &ledger);
        assert_eq!(keys(&issues), ["ledger:account-drift:src"]);
    }

    #[test]
    fn manager_file_missing_or_stale_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        let monitor = MonitorConfig {
            manager_ledger_path: Some(path.clone()),
            ..monitor()
        };
        let (ledger, issue) = load_manager_ledger(&monitor, T0);
        assert!(ledger.is_none());
        let issue = issue.unwrap();
        assert_eq!(issue.key, "ledger:snapshot:manager");
        assert_eq!(issue.initial_delay_secs, 900);

        manager(T0 - 901 * S, 0.0, 0.0).write_atomic(&path).unwrap();
        let (ledger, issue) = load_manager_ledger(&monitor, T0);
        assert!(ledger.is_none());
        assert_eq!(issue.unwrap().key, "ledger:stale:manager");

        manager(T0 - 60 * S, 0.0, 0.0).write_atomic(&path).unwrap();
        let (ledger, issue) = load_manager_ledger(&monitor, T0);
        assert!(ledger.is_some() && issue.is_none());

        let disabled = MonitorConfig::default();
        assert!(matches!(load_manager_ledger(&disabled, T0), (None, None)));
    }
}

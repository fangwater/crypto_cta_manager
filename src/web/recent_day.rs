use super::{
    ApiError, NO_STORE, TimelineQuery, WebState, bad_request, forbidden,
    rebuild_timeline_snapshot_projected, timeline_proto,
};
use crate::host_load::{CpuSample, io_pressure};
use axum::{
    body::Bytes,
    http::header,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;
use tokio::sync::{Notify, RwLock};
use tokio::time::{Instant, sleep_until};

const DAY_MS: i64 = crate::kline::DAY_US / 1_000;
const MINUTE_MS: i64 = crate::kline::MINUTE_US / 1_000;
const MAX_POINTS: usize = 3_500;
const LOAD_CHECK_INTERVAL: Duration = Duration::from_secs(10);
const MAX_LOAD_WAIT: Duration = Duration::from_secs(30);
const MAX_CPU_PERCENT: f64 = 75.0;
const MAX_IO_PRESSURE_PERCENT: f64 = 1.0;

#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct Windows {
    pub(super) account_end_ms: Option<i64>,
    pub(super) strategy_end_ms: Option<i64>,
}

#[derive(Default)]
pub(super) struct Cache {
    dashboard_updated: Notify,
    requested: std::sync::Mutex<VecDeque<(String, bool)>>,
    entries: RwLock<BTreeMap<(String, bool), Entry>>,
}

struct Entry {
    generated_at_us: i64,
    end_ms: i64,
    funding_enabled: BTreeMap<String, bool>,
    windows: Result<crate::theoretical_nav::StrategyWindows, String>,
    paired: bool,
    pending: bool,
    payloads: [Bytes; 4],
}

impl Entry {
    // Keep a coherent pair while a refresh is queued. A permanent error,
    // template change or funding switch must invalidate the old result.
    fn keep_during(&self, next: &Self) -> bool {
        self.paired
            && next.pending
            && self.windows == next.windows
            && self.funding_enabled == next.funding_enabled
    }

    fn authorized(&self, state: &WebState, visible: &BTreeSet<String>) -> bool {
        self.funding_enabled.iter().all(|(id, &enabled)| {
            visible.contains(id) && state.funding.settings(id).enabled == enabled
        }) && state
            .strategy_windows(&self.funding_enabled.keys().cloned().collect::<Vec<_>>())
            .map_err(|error| error.to_string())
            == self.windows
    }
}

impl Cache {
    fn prioritize(&self, id: &str, allocation: bool) {
        let mut queue = self.requested.lock().unwrap();
        if !queue.iter().any(|(queued, _)| queued == id) {
            queue.push_back((id.to_owned(), allocation));
        }
    }

    fn next_account(&self, remaining: &mut VecDeque<String>) -> Option<(String, bool)> {
        let mut queue = self.requested.lock().unwrap();
        if let Some(index) = queue.iter().position(|(id, _)| remaining.contains(id)) {
            let (id, mode) = queue.remove(index)?;
            remaining.retain(|other| other != &id);
            return Some((id, mode));
        }
        Some((remaining.pop_front()?, true))
    }

    pub(super) fn dashboard_updated(&self) {
        self.dashboard_updated.notify_one();
    }

    pub(super) async fn windows(
        &self,
        state: &WebState,
        id: &str,
        visible: &BTreeSet<String>,
    ) -> Windows {
        let entries = self.entries.read().await;
        let end = |allocation| {
            entries
                .get(&(id.to_owned(), allocation))
                .filter(|entry| entry.authorized(state, visible))
                .map(|entry| entry.end_ms)
        };
        Windows {
            account_end_ms: end(false),
            strategy_end_ms: end(true),
        }
    }

    pub(super) async fn response(
        &self,
        state: &WebState,
        query: &TimelineQuery,
        allocation: bool,
        visible: &BTreeSet<String>,
    ) -> Result<Response, ApiError> {
        let ids = super::parse_csv(query.source_ids.as_deref(), false);
        let [id] = ids.as_slice() else {
            return Ok(bad_request("recentDay requires one account".into()));
        };
        if !visible.contains(id) {
            return Ok(forbidden("you are not authorized to view this account"));
        }
        let sources = match crate::managed_accounts::expand(&state.config, &ids) {
            Ok(sources) => sources,
            Err(error) => return Ok(bad_request(error)),
        };
        if !sources.iter().all(|id| visible.contains(id)) {
            return Ok(forbidden(
                "you are not authorized to view one or more accounts",
            ));
        }
        let entries = self.entries.read().await;
        let Some(entry) = entries
            .get(&(id.clone(), allocation))
            .filter(|entry| entry.authorized(state, visible))
        else {
            // Only authorized cache misses can move work forward. Repeated
            // browser polls never start another replay or bypass host pacing.
            self.prioritize(id, allocation);
            return Err(super::AnalysisUnavailable { loading: true }.into());
        };
        if entry.pending {
            self.prioritize(id, allocation);
        }
        let index = match query.view.unwrap_or_default() {
            timeline_proto::View::Portfolio => 0,
            timeline_proto::View::Symbols => 1,
            timeline_proto::View::Strategies => 2,
            timeline_proto::View::Theoretical => 3,
            timeline_proto::View::Sectors => {
                return Ok(bad_request("sector view requires domestic futures".into()));
            }
        };
        Ok((
            NO_STORE,
            [
                (header::CONTENT_TYPE, timeline_proto::CONTENT_TYPE),
                (header::VARY, "Accept"),
            ],
            entry.payloads[index].clone(),
        )
            .into_response())
    }
}

pub(super) fn spawn(state: WebState) {
    spawn_with_pacing(state, LOAD_CHECK_INTERVAL, MAX_LOAD_WAIT);
}

pub(super) fn spawn_with_pacing(state: WebState, check_interval: Duration, max_wait: Duration) {
    let mut visible: BTreeSet<_> = state
        .config
        .sources
        .iter()
        .filter(|source| source.enabled)
        .map(|source| source.id.clone())
        .collect();
    crate::managed_accounts::scope_access(&state.config, &mut visible);
    let accounts = crate::managed_accounts::public_ids(&state.config, &visible);
    if accounts.is_empty() {
        return;
    }
    tokio::spawn(async move {
        loop {
            // Dashboard updates coalesce while this worker finishes the current pass.
            state.recent_day.dashboard_updated.notified().await;
            let mut remaining = accounts.iter().cloned().collect::<VecDeque<_>>();
            while !remaining.is_empty() {
                let mut previous = CpuSample::read().ok();
                let quiet = wait_for_headroom(check_interval, max_wait, || {
                    let current = CpuSample::read().ok();
                    let cpu = current
                        .as_ref()
                        .zip(previous.as_ref())
                        .and_then(|(sample, old)| sample.busy_percent(old));
                    previous = current;
                    let (archives, mirrors, failed) = state.targets.persistence_status();
                    cpu.is_some_and(|usage| usage <= MAX_CPU_PERCENT)
                        && io_pressure().is_ok_and(|pressure| pressure <= MAX_IO_PRESSURE_PERCENT)
                        && archives == 0
                        && mirrors == 0
                        && !failed
                })
                .await;
                let Some((id, allocation)) = state.recent_day.next_account(&mut remaining) else {
                    break;
                };
                if !quiet {
                    tracing::debug!(source_id = id, "1D NAV warmup proceeding after load wait");
                }
                warm_account(&state, &id, &visible, allocation).await;
            }
        }
    });
}

async fn wait_for_headroom(
    check_interval: Duration,
    max_wait: Duration,
    mut quiet: impl FnMut() -> bool,
) -> bool {
    let deadline = Instant::now() + max_wait;
    loop {
        sleep_until((Instant::now() + check_interval).min(deadline)).await;
        if Instant::now() >= deadline {
            return false;
        }
        if quiet() {
            return true;
        }
    }
}

async fn warm_account(state: &WebState, id: &str, visible: &BTreeSet<String>, first: bool) {
    let (mut dashboard, scan_ms) = {
        let cache = state.cache.read().await;
        let Ok(build) = cache.report() else { return };
        (build.dashboard.clone(), build.scan_started_ms)
    };
    // Leave one minute for the most recent closed candles to become readable.
    let end_ms = (scan_ms - MINUTE_MS).div_euclid(MINUTE_MS) * MINUTE_MS;
    let Ok(sources) = crate::managed_accounts::expand(&state.config, &[id.to_owned()]) else {
        return;
    };
    super::managed_accounts::project(&state.config, &mut dashboard, visible);
    let as_of = super::unix_now_us();
    let mut views = VecDeque::from([(first, false), (!first, false)]);
    while let Some((allocation, retry)) = views.pop_front() {
        let key = (id.to_owned(), allocation);
        let windows = state
            .strategy_windows(&sources)
            .map_err(|error| error.to_string());
        let funding_enabled = sources
            .iter()
            .map(|id| (id.clone(), state.funding.settings(id).enabled))
            .collect();
        if state
            .recent_day
            .entries
            .read()
            .await
            .get(&key)
            .is_some_and(|entry| {
                !entry.pending
                    && entry.generated_at_us == dashboard.generated_at_us
                    && entry.end_ms == end_ms
                    && entry.funding_enabled == funding_enabled
                    && entry.windows == windows
            })
        {
            continue;
        }
        let query = TimelineQuery {
            source_ids: Some(id.to_owned()),
            start_ms: Some(start_ms(&dashboard, id, end_ms, allocation)),
            end_ms: Some(end_ms),
            max_points: Some(MAX_POINTS),
            include_theoretical: Some(true),
            recent_day: true,
            warm_as_of_us: Some(as_of),
            ..Default::default()
        };
        match rebuild_timeline_snapshot_projected(
            state.clone(),
            query,
            allocation,
            visible.clone(),
            true,
        )
        .await
        {
            Ok(Ok(snapshot)) => {
                let aggregate = snapshot.theoretical.first().filter(|row| {
                    matches!(
                        row.execution_model,
                        Some(crate::theoretical_execution::ExecutionModel::StrategyTwap(
                            _
                        ))
                    )
                });
                let pending = aggregate.is_some_and(|row| row.loading);
                let paired = aggregate.is_some_and(|row| !row.loading && !row.points.is_empty());
                // The other view often finishes the same missing minutes.
                // Keep the partial response available during a single retry.
                // Never spin while the archive index is still loading.
                if !retry && aggregate.is_some_and(|row| row.loading && row.missing_price_count > 0)
                {
                    views.push_back((allocation, true));
                }
                let encoded = tokio::task::spawn_blocking(move || {
                    use timeline_proto::View::*;
                    let encode = |view| timeline_proto::encode(&snapshot, view).map(Bytes::from);
                    Ok::<_, anyhow::Error>([
                        encode(Portfolio)?,
                        encode(Symbols)?,
                        encode(Strategies)?,
                        encode(Theoretical)?,
                    ])
                })
                .await;
                match encoded {
                    Ok(Ok(payloads)) => {
                        // A template can be edited while the worker is replaying.
                        // Never attach that result to an earlier configuration.
                        if state
                            .strategy_windows(&sources)
                            .map_err(|error| error.to_string())
                            != windows
                        {
                            continue;
                        }
                        state
                            .recent_day
                            .requested
                            .lock()
                            .unwrap()
                            .retain(|(queued, mode)| queued != id || *mode != allocation);
                        let next = Entry {
                            generated_at_us: dashboard.generated_at_us,
                            end_ms,
                            funding_enabled,
                            windows,
                            paired,
                            pending,
                            payloads,
                        };
                        let mut entries = state.recent_day.entries.write().await;
                        if !entries.get(&key).is_some_and(|old| old.keep_during(&next)) {
                            entries.insert(key, next);
                        }
                    }
                    error => tracing::warn!(
                        source_id = id,
                        allocation,
                        ?error,
                        "1D NAV cache encoding failed"
                    ),
                }
            }
            Ok(Err(_)) => {}
            Err(error) => {
                if !retry
                    && error
                        .0
                        .downcast_ref::<crate::nav::minute_marks::PricingUnavailable>()
                        .is_some_and(|e| e.loading)
                {
                    views.push_back((allocation, true));
                }
                tracing::debug!(source_id = id, allocation, error = %error.0, "1D NAV warmup pending")
            }
        }
    }
}

fn start_ms(dashboard: &super::DashboardSnapshot, id: &str, end_ms: i64, allocation: bool) -> i64 {
    let account = dashboard
        .accounts
        .iter()
        .find(|account| account.source_id == id);
    let source = dashboard
        .report
        .sources
        .iter()
        .find(|source| source.source_id == id);
    account
        .and_then(|account| {
            if allocation {
                account.strategy_pnl_start_ts_us
            } else {
                account.account_pnl_start_ts_us
            }
        })
        .or_else(|| {
            source.and_then(|source| {
                source
                    .initial_position_snapshot_ts_us
                    .or(source.first_fill_ts_us)
            })
        })
        .map(|ts| ts.div_euclid(1_000) + i64::from(ts.rem_euclid(1_000) != 0))
        .filter(|&start| start <= end_ms)
        .unwrap_or(end_ms)
        .max(end_ms - DAY_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_refresh_preserves_only_an_authorized_pair_with_the_same_settings() {
        let entry = |paired, pending| Entry {
            generated_at_us: 0,
            end_ms: 0,
            funding_enabled: BTreeMap::from([("source".into(), false)]),
            windows: Ok(Default::default()),
            paired,
            pending,
            payloads: Default::default(),
        };
        let ok = entry(true, false);
        let mut pending = entry(false, true);
        assert!(ok.keep_during(&pending));
        assert!(!pending.keep_during(&pending));
        assert!(!ok.keep_during(&entry(false, false)));
        assert!(!ok.keep_during(&entry(true, false)));
        pending.windows = Err("invalid".into());
        assert!(!ok.keep_during(&pending));
        pending.windows = ok.windows.clone();
        pending.funding_enabled.insert("source".into(), true);
        assert!(!ok.keep_during(&pending));
    }

    #[test]
    fn requested_accounts_jump_the_queue_once_per_pass_in_the_requested_mode() {
        let cache = Cache::default();
        let mut remaining = VecDeque::from(["a".into(), "b".into(), "c".into()]);
        cache.prioritize("c", false);
        cache.prioritize("c", true);
        assert_eq!(cache.requested.lock().unwrap().len(), 1);
        assert_eq!(
            cache.next_account(&mut remaining),
            Some(("c".into(), false))
        );
        cache.prioritize("c", false);
        cache.prioritize("b", true);
        assert_eq!(cache.next_account(&mut remaining), Some(("b".into(), true)));
        assert_eq!(cache.next_account(&mut remaining), Some(("a".into(), true)));
        assert!(cache.next_account(&mut remaining).is_none());
    }

    #[tokio::test]
    async fn pacing_yields_under_load_and_releases_at_the_deadline() {
        let interval = Duration::from_millis(5);
        let start = Instant::now();
        let mut checks = 0;
        assert!(
            wait_for_headroom(interval, Duration::from_secs(2), || {
                checks += 1;
                checks == 2
            })
            .await
        );
        assert_eq!(checks, 2);
        assert!(start.elapsed() >= 2 * interval);

        let start = Instant::now();
        let max_wait = Duration::from_millis(25);
        let quiet = tokio::time::timeout(
            Duration::from_secs(2),
            wait_for_headroom(interval, max_wait, || false),
        )
        .await
        .expect("persistent load must release the worker");
        assert!(!quiet);
        assert!(start.elapsed() >= max_wait);
    }
}

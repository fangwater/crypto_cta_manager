mod managed_accounts;
mod strategy_comparison;
mod strategy_twap;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::virtual_accounts::{self, AccountConfiguration, SaveVirtualAccount};
use anyhow::{Context, Result};
use arrow_array::{ArrayRef, Float64Array, Int64Array, RecordBatch, StringArray, UInt64Array};
use arrow_ipc::{
    CompressionType,
    writer::{IpcWriteOptions, StreamWriter},
};
use arrow_schema::{DataType, Field, Schema};
use axum::extract::{ConnectInfo, Extension, Path, Query, State};
use axum::http::Request;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgPool;
use sqlx::{Connection, Row};
use tokio::sync::RwLock;
use tower_http::trace::TraceLayer;
use tracing::{error, info, warn};

use crate::account_ipc::{LiveAccountReading, LiveEquityHub};
use crate::auth::{self, AuthUser};
use crate::bfusd_auto::{AccountSettings as BfusdAccountSettings, AutoEarnHub};
use crate::config::{AppConfig, FeeRates, SourceConfig, TheoreticalFeeRates};
use crate::kline::KlineStore;
use crate::manager_db::ManagerDb;
use crate::order_config::{
    ExecConfigClient, ExecConfigError, ExecutionAlgorithm, ExecutionFamily, OrderStrategyView,
    SaveOrderParametersRequest, validate_strategy_name,
};
use crate::position_archive::PositionArchive;
use crate::redis_runtime::RedisRuntime;
use crate::reload_notify::ReloadNotifyHub;
use crate::strategy_catalog::{
    self, SaveBindingRequest, SaveBindingSharesRequest, SaveEstimatedFeeRateRequest,
    SaveFeeRatesRequest, SaveOrderStrategyRequest, SavePositionStrategyRequest,
    SaveSymbolContractLeverageRequest,
};
use crate::viz_snapshot::{SourceFactualPositions, VizSnapshotClient};
use crate::{nav, postgres};

mod account_mode;
mod cumulative_funding;
mod equity_history;
mod nav_monitor;
mod nominal_leverage;
mod publication;
#[cfg(test)]
mod publication_tests;
mod recent_day;
mod target_state;
pub(crate) mod timeline_proto;

const NO_STORE: [(header::HeaderName, &str); 1] = [(header::CACHE_CONTROL, "no-store")];
const MANAGER_PUBLISH_CLIENT: &[u8] = include_bytes!("../scripts/manager_publish_client.py");
const MANAGER_PNL_SDK: &[u8] = include_bytes!("../scripts/manager_pnl_sdk.py");
const DEFAULT_POSITION_UPDATE_PAGE_SIZE: usize = 100;
const MAX_POSITION_UPDATE_PAGE_SIZE: usize = 1_000;
/// Successful position requests faster than this are logged at DEBUG only.
const SLOW_POSITION_REQUEST_MS: u64 = 1_000;
const EXPERIMENTAL_ALGORITHM_TOKEN_HEADER: &str = "x-experimental-algorithm-token";
const EXPERIMENTAL_ALGORITHM_TOKEN: &str = "testtest";

fn require_experimental_algorithm_token(
    headers: &HeaderMap,
    required: bool,
) -> std::result::Result<(), &'static str> {
    if !required {
        return Ok(());
    }
    let valid = headers
        .get(EXPERIMENTAL_ALGORITHM_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == EXPERIMENTAL_ALGORITHM_TOKEN);
    valid
        .then_some(())
        .ok_or("valid experimental algorithm token required for POV or Chase")
}

fn changed_override_uses_experimental_algorithm(
    request: &SavePositionStrategyRequest,
    previous: Option<&strategy_catalog::PositionStrategy>,
    order_strategies: &[strategy_catalog::OrderStrategy],
) -> bool {
    request
        .symbol_order_strategy_overrides
        .iter()
        .any(|(symbol, order_strategy_name)| {
            let unchanged = previous
                .and_then(|strategy| strategy.symbol_order_strategy_overrides.get(symbol))
                .is_some_and(|current| current == order_strategy_name);
            !unchanged
                && order_strategies.iter().any(|strategy| {
                    strategy.strategy_name == *order_strategy_name
                        && strategy.order_parameters.algorithm.is_experimental()
                })
        })
}

fn experimental_binding_change_requires_token(
    selected_algorithm: Option<ExecutionAlgorithm>,
    selected_order_name: &str,
    current_order_name: Option<&str>,
    current_shares: Option<f64>,
    requested_shares: f64,
) -> bool {
    selected_algorithm.is_some_and(ExecutionAlgorithm::is_experimental)
        && (current_order_name != Some(selected_order_name)
            || (current_shares == Some(0.0) && requested_shares > 0.0))
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardSnapshot {
    pub generated_at_us: i64,
    pub generation_duration_ms: u64,
    pub refresh_interval_secs: u64,
    pub accounts: Vec<DashboardAccount>,
    pub report: nav::NavReport,
}

#[derive(Clone, Debug, Serialize)]
pub struct DashboardAccount {
    pub source_id: String,
    pub account: String,
    pub venue: String,
    pub enabled: bool,
    /// `exec` (live Exec) or `paper` (theoretical NAV only, no delivery).
    pub kind: crate::config::SourceKind,
    /// Execution legs inside this business account; native accounts have none.
    pub execution_sources: Vec<DashboardAccount>,
    pub gateway_prefix: Option<String>,
    pub configurable: bool,
    pub target_proxy_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_position_symbol_count: Option<usize>,
    /// Current session's grant on this account: "view" or "configure".
    /// Annotated per request after the shared snapshot is filtered.
    pub access_level: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy_twap_enabled: Option<bool>,
    pub can_edit_alias: bool,
    pub display_alias: Option<String>,
    /// Account-level PnL starts from the immutable account snapshot when present.
    pub account_pnl_start_ts_us: Option<i64>,
    /// Strategy PnL starts from a later immutable allocation anchor when present.
    pub strategy_pnl_start_ts_us: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recent_day: Option<recent_day::Windows>,
    pub live_equity_usdt: Option<f64>,
    pub live_equity_status: Option<&'static str>,
    /// True after account_monitor publishes an OKX unified AccountRisk sample.
    pub unified_account: bool,
    /// OKX `mgnRatio` from that sample. Higher is safer; 1.0 is the liquidation boundary.
    pub uni_mmr: Option<f64>,
    pub uni_mmr_status: Option<&'static str>,
    pub funding: crate::funding::FundingSummary,
    pub cumulative_funding: Option<cumulative_funding::CumulativeFunding>,
    pub total_nav_before_fee_quote: Option<f64>,
    pub total_nav_after_fee_quote: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TimelineSnapshot {
    pub generated_at_us: i64,
    pub generation_duration_ms: u64,
    pub report: nav::NavTimelineReport,
    pub theoretical: Vec<crate::theoretical_nav::TheoreticalNavTimeline>,
    pub execution_slippage: Vec<crate::execution_slippage::ExecutionSlippage>,
    pub funding: crate::funding::FundingTimeline,
    pub estimated_funding: crate::funding_rates::FundingEstimate,
}

#[derive(Clone, Debug, Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub source_count: usize,
    pub generated_at_us: i64,
    pub last_attempt_at_us: i64,
    pub refresh_interval_secs: u64,
    pub last_refresh_error: Option<String>,
    pub pending_target_archives: usize,
    pub pending_target_mirrors: usize,
    pub target_persistence_error: bool,
    pub position_archive_retained_from_us: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cold_archive: Option<crate::position_archive::cold::manager::Status>,
}

#[derive(Clone, Debug, Serialize)]
struct ExchangeNavResponse {
    generated_at_us: i64,
    accounts: Vec<ExchangeNavAccount>,
}

#[derive(Clone, Debug, Serialize)]
struct ExchangeNavAccount {
    execution_sources: Vec<ExchangeNavAccount>,
    source_id: String,
    account: String,
    venue: String,
    feed: Option<String>,
    equity_usdt: Option<f64>,
    wallet_balance_usdt: Option<f64>,
    unrealized_pnl_usdt: Option<f64>,
    available_balance_usdt: Option<f64>,
    exchange_ts_ms: Option<i64>,
    status: &'static str,
}

#[derive(Debug, Default)]
struct CacheState {
    loaded: Option<DashboardBuild>,
    last_attempt_at_us: i64,
    last_refresh_error: Option<String>,
}

impl CacheState {
    fn report(&self) -> Result<&DashboardBuild> {
        self.loaded.as_ref().ok_or_else(|| {
            AnalysisUnavailable {
                loading: self.last_refresh_error.is_none(),
            }
            .into()
        })
    }

    fn previous(&self) -> Option<Arc<nav::NavTimelineCache>> {
        self.loaded
            .as_ref()
            .map(|report| report.nav_timelines.clone())
    }

    fn complete(&mut self, result: Result<DashboardBuild>) -> Result<()> {
        match result {
            Ok(build) => {
                self.loaded = Some(build);
                self.last_refresh_error = None;
                Ok(())
            }
            Err(error) => {
                self.last_refresh_error = Some(error.to_string());
                Err(error)
            }
        }
    }
}

#[derive(Debug)]
struct AnalysisUnavailable {
    loading: bool,
}

impl std::fmt::Display for AnalysisUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NAV history is loading or unavailable; retry shortly")
    }
}

impl std::error::Error for AnalysisUnavailable {}

#[derive(Debug)]
struct DashboardBuild {
    dashboard: DashboardSnapshot,
    scan_started_ms: i64,
    nav_histories: Arc<nav::NavSourceHistories>,
    position_snapshots: Arc<nav::SourcePositionSnapshots>,
    strategy_position_snapshots: Arc<nav::SourceStrategyPositionSnapshots>,
    nav_timelines: Arc<nav::NavTimelineCache>,
    theoretical_fees: Arc<BTreeMap<String, TheoreticalFeeRates>>,
    fee_rates: Arc<BTreeMap<String, FeeRates>>,
}

#[derive(Clone)]
struct WebState {
    cache: Arc<RwLock<CacheState>>,
    recent_day: Arc<recent_day::Cache>,
    strategy_twap: Arc<strategy_twap::Settings>,
    dashboard_refresh: Arc<tokio::sync::Mutex<()>>,
    dashboard_reload: Arc<tokio::sync::Notify>,
    configuration_lock: Arc<RwLock<()>>,
    publication_locks: publication::PublicationLocks,
    targets: Arc<target_state::Targets>,
    factual_jobs: Arc<tokio::sync::Semaphore>,
    account_modes: Arc<account_mode::AccountModes>,
    configuration_notify: Arc<tokio::sync::Notify>,
    nav_history_store: Arc<std::sync::Mutex<nav::NavHistoryStore>>,
    config: Arc<AppConfig>,
    pool: PgPool,
    exec_config: ExecConfigClient,
    redis_runtime: RedisRuntime,
    reload_notify: ReloadNotifyHub,
    live_equity: LiveEquityHub,
    account_overview: crate::account_overview::AccountOverview,
    external_overviews: Vec<crate::account_overview::external::ExternalOverview>,
    overview_export: crate::account_overview::export::OverviewExport,
    nav_monitor: Arc<crate::account_overview::nav::Store>,
    position_archive: Arc<PositionArchive>,
    theoretical_targets: Arc<crate::theoretical_nav::TheoreticalTargetCache>,
    klines: Arc<KlineStore>,
    viz_snapshot: VizSnapshotClient,
    refresh_interval_secs: u64,
    auto_earn: AutoEarnHub,
    bnb: crate::bnb_auto::BnbManager,
    funding: crate::funding::FundingHub,
    funding_rates: crate::funding_rates::FundingRateCache,
    funding_daily: Arc<crate::funding_daily::FundingDailyStore>,
    cumulative_funding: Arc<RwLock<BTreeMap<String, cumulative_funding::CumulativeFunding>>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimelineQuery {
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    source_ids: Option<String>,
    symbols: Option<String>,
    max_points: Option<usize>,
    include_theoretical: Option<bool>,
    interval_hours: Option<u32>,
    view: Option<timeline_proto::View>,
    #[serde(default)]
    recent_day: bool,
    // The warm worker freezes one clock for both views and its bounded retry.
    #[serde(skip)]
    warm_as_of_us: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SymbolsQuery {
    source_ids: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StrategyPnlQuery {
    source_id: String,
    strategy_name: String,
    start_ms: i64,
    end_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
struct StrategyPnlSummary {
    valuation: &'static str,
    generated_at_us: i64,
    generation_duration_ms: u64,
    source_id: String,
    account: String,
    strategy_name: String,
    start_ts_us: i64,
    end_ts_us: i64,
    totals: nav::NavTotals,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcquisitionCostQuery {
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    source_ids: Option<String>,
    strategy_name: Option<String>,
    page: Option<usize>,
    page_size: Option<usize>,
    row_symbol: Option<String>,
    row_strategy: Option<String>,
    #[serde(default)]
    row_sort: crate::acquisition_cost::AcquisitionRowSort,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PositionUpdatesQuery {
    after_us: Option<i64>,
    after_seq: Option<u32>,
    limit: Option<usize>,
}

#[derive(Clone, Debug, Serialize)]
struct AcquisitionCostSnapshot {
    generated_at_us: i64,
    generation_duration_ms: u64,
    reports: Vec<crate::acquisition_cost::AcquisitionCostReport>,
}

#[derive(Debug, Deserialize)]
struct StrategyQuery {
    name: String,
}

#[derive(Debug, Serialize)]
struct StrategyListResponse {
    source_id: String,
    strategies: Vec<String>,
}

#[derive(Debug, Serialize)]
struct AuthResponse {
    ok: bool,
}

#[derive(Debug, Serialize)]
struct AuthStatusResponse {
    authenticated: bool,
    setup_required: bool,
    user: Option<auth::UserView>,
    nominal_leverage_available: bool,
}

#[derive(Debug, Serialize)]
struct AuthSessionResponse {
    user: auth::UserView,
}

#[derive(Clone, Debug)]
struct VisibleSources(BTreeSet<String>);

/// Sources the session user may write: the 'configure' subset of the visible
/// grants.
#[derive(Clone, Debug)]
struct ConfigurableSources(BTreeSet<String>);

const POSITION_STRATEGY_PUBLISH_PATH: &str = "/api/catalog/position-strategies";
const POSITION_BATCH_PUBLISH_PATH: &str = "/api/catalog/position-strategies/batch";
const PUBLISH_TOKEN_HEADER: &str = "x-cta-publish-token";
const BATCH_TOKENS_HEADER: &str = "x-cta-publish-tokens";
const MAX_PUBLISH_BODY_BYTES: usize = 1 << 20;

#[derive(Clone)]
struct AuthMiddlewareState {
    pool: PgPool,
    targets: Arc<target_state::Targets>,
    configured_source_ids: BTreeSet<String>,
    config: Arc<AppConfig>,
}

#[derive(Debug, Serialize)]
struct ErrorResponse {
    error: String,
}

#[derive(Debug, Serialize)]
struct BindingPublishResult {
    source_id: String,
    binding_name: String,
    shares: f64,
    published: Option<OrderStrategyView>,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct SavedPositionStrategyResponse {
    #[serde(flatten)]
    strategy: strategy_catalog::PositionStrategy,
    publishes: Vec<BindingPublishResult>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveExecOrderRateLimitsRequest {
    exec_order_rate_limit_per_min: i64,
    exec_order_rate_limit_10s: i64,
}

struct ApiError(anyhow::Error);

impl<E> From<E> for ApiError
where
    E: Into<anyhow::Error>,
{
    fn from(error: E) -> Self {
        Self(error.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let Some(analysis) = self.0.downcast_ref::<AnalysisUnavailable>() {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                NO_STORE,
                [(header::RETRY_AFTER, "2")],
                Json(serde_json::json!({
                    "loading": analysis.loading,
                    "error": if analysis.loading { "净值历史正在加载，请稍后重试" } else { "净值历史暂不可用，请稍后重试" },
                })),
            )
                .into_response();
        }
        if let Some(pricing) = self
            .0
            .downcast_ref::<nav::minute_marks::PricingUnavailable>()
        {
            let status = if pricing.loading {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            };
            return (status, NO_STORE, Json(pricing)).into_response();
        }
        error!(error = ?self.0, "CTA web API request failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: "internal server error".to_string(),
            }),
        )
            .into_response()
    }
}

pub async fn serve(config: AppConfig, bind: SocketAddr, refresh_interval_secs: u64) -> Result<()> {
    if refresh_interval_secs == 0 {
        anyhow::bail!("web refresh interval must be greater than zero");
    }

    let reader_root = config
        .kline
        .rocksdb_path
        .parent()
        .context("Manager RocksDB has no parent")?
        .join("run/exec-readers");
    let mut protected = vec![config.kline.rocksdb_path.as_path()];
    protected.extend(
        config
            .sources
            .iter()
            .map(|source| source.rocksdb_path.as_path()),
    );
    let _source_readers = crate::rocks_source::configure_source_readers(&reader_root, &protected)?;

    let database_url = config.database_url()?;
    let pool = postgres::connect(&database_url, config.database.max_connections).await?;
    postgres::register_sources(&pool, &config.sources).await?;
    crate::kline::validate_host_configs(&config)?;
    // These do not depend on one another. Keep both behind the admission
    // barrier, before starting workers or listening for publisher requests.
    let path = config.kline.rocksdb_path.clone();
    let (modes, opened) = tokio::join!(
        account_mode::AccountModes::initialize(&config.sources),
        tokio::task::spawn_blocking(move || ManagerDb::open(&path)),
    );
    let account_modes = Arc::new(modes?);
    let manager_db = opened.context("Manager storage startup failed")??;
    let exec_config = ExecConfigClient::new(config.order_config.request_timeout_secs)?;
    let redis_runtime = RedisRuntime::connect(config.redis.clone())?;
    redis_runtime.spawn_keepalive();
    redis_runtime.spawn_exec_order_rate_limit_defaults(config.sources.clone());
    crate::market_rules::spawn(
        config.sources.clone(),
        redis_runtime.clone(),
        config.kline.local_ip,
    );
    let reload_notify = ReloadNotifyHub::spawn();
    let funds_gate = Arc::new(tokio::sync::Mutex::new(()));
    let treasury_egress = crate::bfusd_auto::TreasuryEgress::new(config.treasury.clone());
    let bnb = crate::bnb_auto::BnbManager::new(
        &config,
        funds_gate.clone(),
        treasury_egress.clone(),
        redis_runtime.clone(),
        reload_notify.clone(),
    )?;
    let auto_earn = AutoEarnHub::new(&config, funds_gate, treasury_egress)?;
    anyhow::ensure!(
        (1..=256).contains(&config.dashboard.compute_threads),
        "dashboard.compute_threads must be between 1 and 256"
    );
    crate::analysis::initialize(config.dashboard.compute_threads)?;
    let live_equity = LiveEquityHub::spawn(&config);
    let viz_snapshot = VizSnapshotClient::new(config.order_config.request_timeout_secs)?;
    let account_overview = crate::account_overview::AccountOverview::open(manager_db.clone())?;
    let mut external_overviews = vec![];
    for settings in std::iter::once(&config.dashboard.nav_overview)
        .chain(&config.dashboard.external_overviews)
        .filter(|s| s.enabled)
    {
        let provider = crate::account_overview::external::ExternalOverview::new(settings.clone());
        provider.initialize(&pool).await?;
        provider.spawn(pool.clone())?;
        external_overviews.push(provider);
    }
    let overview_export = crate::account_overview::export::OverviewExport::new(
        &config.dashboard.overview_export,
        &config.sources,
    )?;
    account_overview.spawn(
        config.sources.clone(),
        live_equity.clone(),
        viz_snapshot.clone(),
    );
    let position_archive = Arc::new(PositionArchive::open_with_cold(
        manager_db.clone(),
        config.archive.cold.clone(),
    )?);
    let targets = Arc::new(target_state::Targets::new(
        config.dashboard.grant_only_sources.clone(),
    ));
    targets.load(&pool, &position_archive).await?;
    {
        let pending = targets.clone();
        crate::position_archive::cold::manager::spawn(position_archive.clone(), move || {
            let (n, _, failed) = pending.persistence_status();
            (n, failed)
        });
        let pending = targets.clone();
        crate::position_archive::rewrite::spawn(position_archive.clone(), move || {
            let (n, _, failed) = pending.persistence_status();
            (n, failed)
        });
    }
    if let Some(socket) = &config.archive.socket {
        let targets = targets.clone();
        crate::position_archive::retention::start_socket(
            position_archive.clone(),
            socket,
            move |before| targets.ensure_archive_since(before.0),
        )?;
    }
    let klines = Arc::new(KlineStore::from_db(
        manager_db.clone(),
        config.kline.clone(),
    )?);
    klines.spawn_defaults();
    let theoretical_targets = crate::theoretical_nav::TheoreticalTargetCache::new(
        Arc::new(config.clone()),
        position_archive.clone(),
    );
    let history_store =
        nav::NavHistoryStore::with_daily(nav::daily::DailyFifoStore::open(manager_db.clone())?);
    let nav_history_store = Arc::new(std::sync::Mutex::new(history_store));
    let cache = Arc::new(RwLock::new(CacheState::default()));
    let dashboard_refresh = Arc::new(tokio::sync::Mutex::new(()));

    let configured_source_ids = config
        .sources
        .iter()
        .map(|source| source.id.clone())
        .collect::<BTreeSet<_>>();
    let funding = crate::funding::FundingHub::new(&config);
    funding.load(&pool, &config).await?;
    let funding_rates = crate::funding_rates::FundingRateCache::new(config.funding_rates.clone())?;
    let nav_monitor = Arc::new(crate::account_overview::nav::Store::open(
        manager_db.clone(),
    )?);
    let strategy_twap = Arc::new(strategy_twap::Settings::open(manager_db.clone(), &config)?);
    let funding_daily = Arc::new(crate::funding_daily::FundingDailyStore::open(manager_db)?);
    funding_rates.spawn_refresh();
    let state = WebState {
        cache,
        strategy_twap,
        recent_day: Arc::default(),
        dashboard_refresh,
        dashboard_reload: Arc::default(),
        configuration_lock: Arc::new(RwLock::new(())),
        publication_locks: Default::default(),
        targets,
        factual_jobs: Arc::new(tokio::sync::Semaphore::new(4)),
        account_modes,
        configuration_notify: Arc::new(tokio::sync::Notify::new()),
        nav_history_store,
        config: Arc::new(config),
        pool: pool.clone(),
        exec_config,
        redis_runtime,
        reload_notify,
        live_equity,
        account_overview,
        external_overviews,
        overview_export,
        nav_monitor,
        position_archive,
        theoretical_targets,
        klines,
        viz_snapshot,
        refresh_interval_secs,
        auto_earn: auto_earn.clone(),
        bnb: bnb.clone(),
        funding,
        funding_rates,
        funding_daily,
        cumulative_funding: Arc::default(),
    };
    target_state::spawn(&state);

    let app = Router::new()
        .route("/api/auth/status", get(auth_status))
        .route("/api/auth/register", post(auth_register))
        .route("/api/auth/login", post(auth_login))
        .route("/api/auth/logout", post(auth_logout))
        .route("/api/auth/verify", get(auth_verify))
        .route("/api/auth/users", get(auth_users).post(auth_create_user))
        .route("/api/auth/users/{user_id}/sources", put(auth_user_sources))
        .route("/api/auth/users/{user_id}/role", put(auth_user_role))
        .route("/api/health", get(health))
        .route(
            "/api/integrations/account-overview",
            get(export_account_overview),
        )
        .route("/api/nav/exchange", get(exchange_nav))
        .route(
            "/api/manager_publish_client.py",
            get(manager_publish_client),
        )
        .route("/api/manager_sdk.py", get(manager_sdk))
        .route("/api/manager_pnl_sdk.py", get(manager_sdk))
        .route("/api/dashboard", get(dashboard))
        .route("/api/account-overview", get(account_overview_report))
        .route(
            "/api/catalog/nominal-leverage",
            get(nominal_leverage::settings),
        )
        .route(
            "/api/catalog/position-strategies/{name}/nominal-amount",
            put(nominal_leverage::save_amount),
        )
        .route(
            "/api/catalog/accounts/{source_id}/nominal-leverage",
            put(nominal_leverage::save_account),
        )
        .route(
            "/api/catalog/accounts/{source_id}/strategy-twap",
            put(strategy_twap::save),
        )
        .route(
            "/api/catalog/accounts/{source_id}/share-roll",
            put(nominal_leverage::save_roll),
        )
        .route("/api/account-overview/nav", get(nav_monitor::report))
        .route(
            "/api/integrations/account-overview/nav",
            get(nav_monitor::export),
        )
        .route(
            "/api/account-overview/external-access",
            get(external_overview_access),
        )
        .route(
            "/api/account-overview/external-access/{source_id}",
            put(save_external_overview_access),
        )
        .route("/api/symbols", get(list_symbols))
        .route("/api/timeline", get(timeline))
        .route("/api/account-timeline", get(account_timeline))
        .route("/api/pnl/account", get(account_pnl_arrow))
        .route("/api/pnl/strategies", get(strategies_pnl_arrow))
        .route("/api/pnl/strategy", get(strategy_pnl))
        .route("/api/pnl/strategy/summary", get(strategy_pnl_summary))
        .route("/api/catalog/acquisition-cost", get(acquisition_cost))
        .route("/api/catalog/kline-status", get(kline_status))
        .route("/api/catalog/position-updates", get(position_updates))
        .route("/api/order-config/auth", post(order_config_auth))
        .route(
            "/api/order-config/{source_id}/strategies",
            get(order_config_strategies),
        )
        .route(
            "/api/order-config/{source_id}/strategy",
            get(order_config_strategy),
        )
        .route(
            "/api/order-config/{source_id}/order-parameters",
            post(save_order_parameters),
        )
        .merge(position_publish_routes())
        .route(
            "/api/catalog/position-strategies-access",
            get(list_position_access),
        )
        .route(
            "/api/catalog/position-strategies/{name}/publish-token",
            put(save_position_publish_token),
        )
        .route(
            "/api/catalog/position-strategies/{name}/publish-token/reset",
            post(reset_position_publish_token),
        )
        .route(
            "/api/catalog/position-strategies/{name}/managers",
            put(save_position_managers),
        )
        .route(
            "/api/catalog/position-strategies/{name}/grants",
            put(save_position_grants),
        )
        .route(
            "/api/catalog/publish-tokens",
            get(list_fallback_tokens).post(add_fallback_token),
        )
        .route(
            "/api/catalog/publish-tokens/{token_id}",
            delete(delete_fallback_token),
        )
        .route(
            "/api/catalog/order-strategies",
            get(list_order_strategies).post(save_order_strategy),
        )
        .route(
            "/api/catalog/order-strategies/{name}",
            delete(delete_order_strategy),
        )
        .route("/api/catalog/accounts/{source_id}", get(get_account_studio))
        .route(
            "/api/catalog/accounts/{source_id}/shares-history",
            get(get_account_shares_history),
        )
        .route(
            "/api/catalog/accounts/{source_id}/daily-equity",
            get(equity_history::report),
        )
        .route(
            "/api/catalog/accounts/{source_id}/funding",
            get(get_account_funding).put(save_account_funding),
        )
        .route(
            "/api/catalog/accounts/{source_id}/bnb-auto",
            get(get_account_bnb).put(save_account_bnb),
        )
        .route(
            "/api/catalog/accounts/{source_id}/bnb-auto/run",
            post(run_account_bnb),
        )
        .route(
            "/api/catalog/accounts/{source_id}/bnb-auto/preview",
            post(preview_account_bnb),
        )
        .route(
            "/api/catalog/accounts/{source_id}/bnb-auto/acknowledge",
            post(acknowledge_account_bnb),
        )
        .route(
            "/api/catalog/accounts/{source_id}/bfusd-auto",
            get(get_account_bfusd_auto).put(save_account_bfusd_auto),
        )
        .route(
            "/api/catalog/accounts/{source_id}/bfusd-auto/run",
            post(run_account_bfusd_auto),
        )
        .route(
            "/api/catalog/accounts/{source_id}/bfusd-auto/resume",
            post(resume_account_bfusd_auto),
        )
        .route(
            "/api/catalog/accounts/{source_id}/exec-order-rate-limits",
            get(get_account_exec_order_rate_limits).put(save_account_exec_order_rate_limits),
        )
        .route(
            "/api/catalog/accounts/{source_id}/grants",
            get(list_account_grants).put(save_account_grants),
        )
        .route(
            "/api/catalog/accounts/{source_id}/alias",
            put(save_account_alias),
        )
        .route(
            "/api/catalog/accounts/{source_id}/estimated-fee-rate",
            put(save_account_estimated_fee_rate),
        )
        .route(
            "/api/catalog/accounts/{source_id}/fee-rates",
            put(save_account_fee_rates),
        )
        .route(
            "/api/catalog/accounts/{source_id}/exchange-fees",
            get(get_account_exchange_fee_rates),
        )
        .route(
            "/api/catalog/accounts/{source_id}/contract-leverage",
            get(get_account_symbol_contract_leverage).put(save_account_symbol_contract_leverage),
        )
        .route(
            "/api/catalog/virtual-accounts",
            get(list_virtual_accounts).post(create_virtual_account),
        )
        .route(
            "/api/catalog/virtual-accounts/{virtual_id}",
            put(save_virtual_account).delete(delete_virtual_account),
        )
        .route(
            "/api/catalog/virtual-accounts/users",
            get(list_virtual_grantees),
        )
        .route(
            "/api/catalog/virtual-accounts/{virtual_id}/grants",
            put(save_virtual_grants),
        )
        .route(
            "/api/catalog/accounts/{source_id}/configuration",
            put(save_account_configuration),
        )
        .route(
            "/api/catalog/accounts/{source_id}/bindings",
            post(save_account_binding),
        )
        .route(
            "/api/catalog/accounts/{source_id}/bindings/{binding_name}",
            delete(delete_account_binding),
        )
        .route(
            "/api/catalog/accounts/{source_id}/bindings/{binding_name}/shares",
            put(save_account_binding_shares),
        )
        .route(
            "/api/catalog/accounts/{source_id}/bindings/{binding_name}/publish",
            post(publish_account_binding),
        )
        .route(
            "/api/catalog/accounts/{source_id}/bindings/{binding_name}/target-preview",
            get(preview_account_binding_targets),
        )
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(
            AuthMiddlewareState {
                pool: pool.clone(),
                targets: state.targets.clone(),
                configured_source_ids,
                config: state.config.clone(),
            },
            auth_middleware,
        ))
        .layer(
            tower_http::compression::CompressionLayer::new()
                .gzip(true)
                .compress_when(tower_http::compression::predicate::Predicate::and(
                    tower_http::compression::predicate::DefaultPredicate::new(),
                    timeline_proto::compressible,
                )),
        )
        .layer(TraceLayer::new_for_http());
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("failed to bind CTA web API to {bind}"))?;
    // All publication authorization/account-mode checks have completed. NAV is
    // optional for publication and its first build must not delay HTTP binding.
    let persistence = state.targets.clone();
    let shutdown_persistence = persistence.clone();
    tokio::spawn(refresh_loop(state.clone()));
    nominal_leverage::spawn(state.clone());
    spawn_configuration_publisher(state);
    info!(%bind, refresh_interval_secs, "CTA web API started");

    let result = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        shutdown_persistence.close();
        let (archives, mirrors, failed) = shutdown_persistence.persistence_status();
        info!(
            archives,
            mirrors, failed, "target admission closed for shutdown"
        );
    })
    .await
    .context("CTA web API stopped unexpectedly");
    if tokio::time::timeout(Duration::from_secs(10), persistence.drain_archive())
        .await
        .is_err()
    {
        warn!(
            pending = persistence.persistence_status().0,
            "shutdown archive drain timed out; unpersisted targets may be lost"
        );
    }
    let (archives, mirrors, failed) = persistence.persistence_status();
    info!(archives, mirrors, failed, "CTA HTTP shutdown complete");
    result
}

async fn auth_middleware(
    State(auth_state): State<AuthMiddlewareState>,
    mut request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if matches!(
        path,
        "/api/auth/status"
            | "/api/auth/register"
            | "/api/auth/login"
            | "/api/auth/logout"
            | "/api/symbols"
            | "/api/integrations/account-overview"
            | "/api/integrations/account-overview/nav"
    ) {
        return next.run(request).await;
    }
    if matches!(
        path,
        POSITION_STRATEGY_PUBLISH_PATH | POSITION_BATCH_PUBLISH_PATH
    ) && request.method() == axum::http::Method::POST
    {
        return prepare_position_publish(&auth_state, request, next).await;
    }
    let token = auth::extract_session_cookie(
        request
            .headers()
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok()),
    );
    let user = match token {
        Some(token) => match auth::load_session(&auth_state.pool, &token).await {
            Ok(Some(user)) => user,
            Ok(None) => return unauthorized("login required"),
            Err(error) => {
                error!(error = ?error, "failed to load authentication session");
                return internal_error();
            }
        },
        None => return unauthorized("login required"),
    };
    let source_id = source_id_from_path(path);
    let read_only = matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    );
    // Account grants are tiered: 'view' reads the account, 'configure' also
    // writes it. Global catalog/access mutations remain admin-only, except
    // order templates, owned/delegated Virtual accounts, strategy grant edits
    // and creator-owned strategy token edits.
    let access = match manager_source_access(
        &auth_state.pool,
        &user,
        &auth_state.configured_source_ids,
        &auth_state.config,
    )
    .await
    {
        Ok(access) => access,
        Err(error) => {
            error!(error = ?error, "failed to resolve source permissions");
            return internal_error();
        }
    };
    if let Some(message) =
        request_permission_error(user.is_admin(), read_only, source_id, path, &access)
    {
        return forbidden(message);
    }
    request.extensions_mut().insert(user);
    request.extensions_mut().insert(VisibleSources(access.view));
    request
        .extensions_mut()
        .insert(ConfigurableSources(access.configure));
    next.run(request).await
}

async fn manager_source_access(
    pool: &PgPool,
    user: &AuthUser,
    configured: &BTreeSet<String>,
    config: &AppConfig,
) -> Result<auth::SourceAccess> {
    let mut access = auth::allowed_source_access_with_grants(
        pool,
        user,
        configured,
        &config.dashboard.source_viewers,
        &config.dashboard.grant_only_sources,
    )
    .await?;
    crate::managed_accounts::scope_access(config, &mut access.view);
    crate::managed_accounts::scope_access(config, &mut access.configure);
    Ok(access)
}

fn request_permission_error(
    is_admin: bool,
    read_only: bool,
    source_id: Option<&str>,
    path: &str,
    access: &auth::SourceAccess,
) -> Option<&'static str> {
    if source_id.is_some_and(|source_id| !access.view.contains(source_id)) {
        return Some("you are not authorized to view or configure this account");
    }
    if read_only {
        return None;
    }
    if let Some(source_id) = source_id {
        if path == format!("/api/catalog/accounts/{source_id}/alias") {
            return None;
        }
        if !access.configure.contains(source_id) {
            return Some("you are not authorized to configure this account");
        }
        return None;
    }
    if is_admin {
        return None;
    }
    if path == "/api/catalog/order-strategies"
        || path
            .strip_prefix("/api/catalog/order-strategies/")
            .is_some_and(|name| !name.is_empty() && !name.contains('/'))
    {
        return None;
    }
    if path == "/api/catalog/virtual-accounts"
        || path
            .strip_prefix("/api/catalog/virtual-accounts/")
            .is_some_and(|tail| {
                let parts: Vec<_> = tail.split('/').collect();
                !parts[0].is_empty()
                    && (parts.len() == 1 || (parts.len() == 2 && parts[1] == "grants"))
            })
    {
        // Handlers enforce creator/delegated-manager authorization per Virtual.
        return None;
    }
    // Grant and token edits reach their own strategy-level checks in the
    // handlers; other account-less writes stay administrator-only.
    if path.starts_with("/api/catalog/position-strategies/")
        && (path.ends_with("/grants")
            || path.ends_with("/nominal-amount")
            || path.ends_with("/publish-token")
            || path.ends_with("/publish-token/reset"))
    {
        return None;
    }
    Some("administrator permission required")
}

/// Machine publishers may omit the session. Authorization runs in the save
/// handler under the configuration lock, so concurrent creates of the same
/// name cannot overwrite a strategy before its creator's permissions are read.
async fn prepare_position_publish(
    auth_state: &AuthMiddlewareState,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_PUBLISH_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return bad_request("position publish body is too large".to_string()),
    };
    let mut session_user = None;
    if let Some(token) = auth::extract_session_cookie(
        parts
            .headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok()),
    ) {
        session_user = auth_state.targets.session(&token);
    }

    let mut request = Request::from_parts(parts, axum::body::Body::from(bytes));
    if let Some(user) = session_user {
        request.extensions_mut().insert(user);
    }
    next.run(request).await
}

fn position_publish_allowed(
    user: Option<&AuthUser>,
    access: Option<&strategy_catalog::PositionAccess>,
    token_matches: bool,
) -> bool {
    let Some(access) = access else {
        // Creating a strategy always requires a valid login, including when
        // the caller holds a global fallback publish token.
        return user.is_some();
    };
    user.is_some_and(|user| {
        user.is_admin()
            || access.user_can_publish(user.user_id)
            || access.user_can_configure(user.user_id)
    }) || token_matches
        // Existing tokenless strategies retain their machine-publish contract.
        || (user.is_none() && !access.token_required())
}

fn source_id_from_path(path: &str) -> Option<&str> {
    if path == "/api/order-config/auth" {
        return None;
    }
    let prefixes = [
        "/api/catalog/accounts/",
        "/api/order-config/",
        "/api/pnl/strategy",
    ];
    let prefix = prefixes.iter().find(|prefix| path.starts_with(**prefix))?;
    let rest = path.strip_prefix(prefix)?.trim_matches('/');
    if *prefix == "/api/order-config/" {
        return rest.split('/').next().filter(|value| !value.is_empty());
    }
    if *prefix == "/api/pnl/strategy" {
        return None;
    }
    rest.split('/').next().filter(|value| !value.is_empty())
}

async fn session_user_view(state: &WebState, user: &AuthUser) -> Result<auth::UserView, ApiError> {
    let configured = state
        .config
        .sources
        .iter()
        .map(|source| source.id.clone())
        .collect();
    let boundary = auth::visible_source_boundary(
        &configured,
        &state.config.dashboard.source_viewers,
        Some(&user.username),
    );
    let mut view = auth::user_view(&state.pool, user).await?;
    view.source_grants
        .retain(|grant| boundary.contains(&grant.source_id));
    Ok(view)
}

async fn auth_status(
    State(state): State<WebState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let user = load_request_user(&state.pool, &headers).await?;
    let setup_required = !auth::has_users(&state.pool).await?;
    let response = AuthStatusResponse {
        authenticated: user.is_some(),
        setup_required,
        nominal_leverage_available: true,
        user: match user {
            Some(user) => Some(session_user_view(&state, &user).await?),
            None => None,
        },
    };
    Ok((NO_STORE, Json(response)).into_response())
}

/// Self-registration only bootstraps the very first administrator. Once any
/// user exists, accounts are created by admins through POST /api/auth/users.
async fn auth_register(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(request): Json<auth::RegisterRequest>,
) -> Result<Response, ApiError> {
    let _sessions = state.targets.session_mutations.lock().await;
    if auth::has_users(&state.pool).await? {
        let user = load_request_user(&state.pool, &headers).await?;
        if !user.as_ref().is_some_and(AuthUser::is_admin) {
            return Ok(forbidden(
                "self-registration is closed; ask an administrator to create your account",
            ));
        }
    }
    let user = match auth::register(&state.pool, request).await {
        Ok(user) => user,
        Err(error) => return Ok(bad_request(error.to_string())),
    };
    let (token, expires_at_us) = auth::create_session(&state.pool, user.user_id).await?;
    state
        .targets
        .insert_session(&token, user.clone(), expires_at_us);
    let view = session_user_view(&state, &user).await?;
    Ok((
        [(
            header::SET_COOKIE,
            HeaderValue::from_str(&auth::session_cookie(&token))?,
        )],
        NO_STORE,
        Json(AuthSessionResponse { user: view }),
    )
        .into_response())
}

async fn auth_login(
    State(state): State<WebState>,
    Json(request): Json<auth::LoginRequest>,
) -> Result<Response, ApiError> {
    let _sessions = state.targets.session_mutations.lock().await;
    let user = match auth::login(&state.pool, request).await {
        Ok(user) => user,
        Err(_) => return Ok(unauthorized("invalid username or password")),
    };
    let (token, expires_at_us) = auth::create_session(&state.pool, user.user_id).await?;
    state
        .targets
        .insert_session(&token, user.clone(), expires_at_us);
    let view = session_user_view(&state, &user).await?;
    Ok((
        [(
            header::SET_COOKIE,
            HeaderValue::from_str(&auth::session_cookie(&token))?,
        )],
        NO_STORE,
        Json(AuthSessionResponse { user: view }),
    )
        .into_response())
}

async fn auth_logout(
    State(state): State<WebState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let _sessions = state.targets.session_mutations.lock().await;
    if let Some(token) = auth::extract_session_cookie(
        headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok()),
    ) {
        auth::delete_session(&state.pool, &token).await?;
        state.targets.remove_session(&token);
    }
    Ok((
        [(
            header::SET_COOKIE,
            HeaderValue::from_static(auth::clear_session_cookie()),
        )],
        StatusCode::NO_CONTENT,
    )
        .into_response())
}

/// Used by the gateway's auth_request for direct Exec Viz/Config links.
/// The source ID is injected by the per-source Nginx location and is never
/// trusted from the browser.
#[path = "web/cta_config_access.rs"]
mod cta_config_access;

async fn auth_verify(
    State(state): State<WebState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let Some(user) = load_request_user(&state.pool, &headers).await? else {
        return Ok(unauthorized("login required"));
    };
    let source_id = headers
        .get("x-cta-source-id")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let configured = state
        .config
        .sources
        .iter()
        .map(|source| source.id.clone())
        .collect();
    let access = manager_source_access(&state.pool, &user, &configured, &state.config).await?;
    let configure = headers
        .get("x-cta-access")
        .and_then(|value| value.to_str().ok())
        == Some("configure");
    if !cta_config_access::permitted(&access, source_id, configure) {
        return Ok(forbidden(
            "you are not authorized for every account in this scope",
        ));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

fn project_user_grants(config: &AppConfig, grants: &mut Vec<auth::SourceGrantView>) {
    let original = grants.clone();
    grants.retain(|g| crate::managed_accounts::parent_id(config, &g.source_id).is_none());
    for (id, account) in &config.accounts {
        if let Some(legs) = account
            .source_ids
            .iter()
            .map(|id| original.iter().find(|g| &g.source_id == id))
            .collect::<Option<Vec<_>>>()
        {
            grants.push(auth::SourceGrantView {
                source_id: id.clone(),
                access_level: if legs.iter().all(|g| g.access_level == "configure") {
                    "configure"
                } else {
                    "view"
                }
                .into(),
            });
        }
    }
}

async fn auth_users(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Extension(configurable): Extension<ConfigurableSources>,
) -> Result<Response, ApiError> {
    let mut users = auth::list_users(&state.pool).await?;
    // Grant managers pick grantees from the user list too, but only admins may
    // see each user's account grants.
    if !user.is_admin() {
        for target in &mut users {
            target.source_grants.clear();
        }
    }
    for target in &mut users {
        target
            .source_grants
            .retain(|grant| configurable.0.contains(&grant.source_id));
        project_user_grants(&state.config, &mut target.source_grants);
    }
    Ok((NO_STORE, Json(users)).into_response())
}

async fn auth_create_user(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Json(request): Json<auth::CreateUserRequest>,
) -> Result<Response, ApiError> {
    if !user.is_admin() {
        return Ok(forbidden("administrator permission required"));
    }
    match auth::create_user(&state.pool, request).await {
        Ok(view) => Ok((NO_STORE, Json(view)).into_response()),
        Err(error) => Ok(bad_request(error.to_string())),
    }
}

async fn auth_user_sources(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Extension(mut configurable): Extension<ConfigurableSources>,
    Path(user_id): Path<i64>,
    Json(request): Json<auth::SetSourcesRequest>,
) -> Result<Response, ApiError> {
    if !user.is_admin() {
        return Ok(forbidden("administrator permission required"));
    }
    let _publication_edit = if !state
        .config
        .dashboard
        .grant_only_sources
        .is_disjoint(&configurable.0)
    {
        let edit = state.targets.edit(&state.configuration_lock).await;
        let configured = state
            .config
            .sources
            .iter()
            .map(|source| source.id.clone())
            .collect();
        configurable.0 = manager_source_access(&state.pool, &user, &configured, &state.config)
            .await?
            .configure;
        Some(edit)
    } else {
        None
    };
    if request
        .grants
        .iter()
        .any(|grant| !configurable.0.contains(grant.source_id.trim()))
    {
        return Ok(forbidden("you are not authorized to manage this account"));
    }
    let mut grants = Vec::new();
    for grant in &request.grants {
        let ids = match crate::managed_accounts::expand(
            &state.config,
            &[grant.source_id.trim().to_string()],
        ) {
            Ok(ids) => ids,
            Err(error) => return Ok(bad_request(error)),
        };
        grants.extend(ids.into_iter().map(|source_id| auth::SourceGrantInput {
            source_id,
            access_level: grant.access_level.clone(),
        }));
    }
    match auth::set_sources(&state.pool, user_id, &grants, &configurable.0).await {
        Ok(mut view) => {
            view.source_grants
                .retain(|grant| configurable.0.contains(&grant.source_id));
            project_user_grants(&state.config, &mut view.source_grants);
            Ok((NO_STORE, Json(view)).into_response())
        }
        Err(error) => Ok(bad_request(error.to_string())),
    }
}

async fn auth_user_role(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Extension(configurable): Extension<ConfigurableSources>,
    Path(user_id): Path<i64>,
    Json(request): Json<auth::SetRoleRequest>,
) -> Result<Response, ApiError> {
    // Roles change publication authorization for every cached session. Keep
    // admission closed until the catalog/session reload observes the new role.
    let _publication_edit = state.targets.edit(&state.configuration_lock).await;
    if !user.is_admin() {
        return Ok(forbidden("administrator permission required"));
    }
    match auth::set_role(&state.pool, user_id, &request.role).await {
        Ok(mut view) => {
            view.source_grants
                .retain(|grant| configurable.0.contains(&grant.source_id));
            Ok((NO_STORE, Json(view)).into_response())
        }
        Err(error) => Ok(bad_request(error.to_string())),
    }
}

async fn load_request_user(
    pool: &PgPool,
    headers: &HeaderMap,
) -> Result<Option<AuthUser>, ApiError> {
    let Some(token) = auth::extract_session_cookie(
        headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok()),
    ) else {
        return Ok(None);
    };
    Ok(auth::load_session(pool, &token).await?)
}

#[derive(Default, Deserialize)]
struct AccountOverviewQuery {
    date: Option<String>,
}

async fn account_overview_report(
    State(state): State<WebState>,
    Query(query): Query<AccountOverviewQuery>,
    Extension(visible): Extension<VisibleSources>,
    Extension(user): Extension<AuthUser>,
) -> Result<Response, ApiError> {
    let date = match query
        .date
        .as_deref()
        .map(crate::account_overview::selected_day)
        .transpose()
    {
        Ok(date) => date,
        Err(error) => return Ok(bad_request(error.to_string())),
    };
    if date.is_some_and(|date| date > crate::account_overview::day_start(unix_now_ms())) {
        return Ok(bad_request("future date is unavailable".into()));
    }
    let sources = state
        .config
        .sources
        .iter()
        .filter(|source| source.enabled && visible.0.contains(&source.id))
        .cloned()
        .collect::<Vec<_>>();
    let hub = state.account_overview.clone();
    let settings = state.config.dashboard.overview_alerts.clone();
    let mut report = tokio::task::spawn_blocking(move || hub.report(&sources, date, &settings))
        .await
        .map_err(|error| anyhow::anyhow!("account overview task failed: {error}"))??;
    let aliases = postgres::load_source_aliases(&state.pool).await?;
    for account in &mut report.accounts {
        if let Some(alias) = aliases.get(&account.source_id) {
            account.account.clone_from(alias);
        }
    }
    crate::managed_accounts::project_overview(&state.config, &mut report);
    for account in &mut report.accounts {
        if let Some(alias) = aliases.get(&account.source_id) {
            account.account.clone_from(alias);
        }
    }
    if date.is_none() {
        nominal_leverage::apply_to_overview(&state, &mut report).await;
    }
    for provider in &state.external_overviews {
        provider
            .merge(
                &state.pool,
                &user,
                date,
                &state.config.dashboard.overview_alerts,
                &mut report,
            )
            .await?;
    }
    Ok((NO_STORE, Json(report)).into_response())
}

async fn external_overview_access(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
) -> Result<Response, ApiError> {
    if !user.is_admin() {
        return Ok(forbidden("administrator permission required"));
    }
    Ok((
        NO_STORE,
        Json({
            let mut rows = vec![];
            for provider in state
                .external_overviews
                .iter()
                .filter(|p| p.user_allowed(&user))
            {
                if let serde_json::Value::Array(accounts) = provider.access(&state.pool).await? {
                    rows.extend(accounts);
                }
            }
            rows
        }),
    )
        .into_response())
}

async fn export_account_overview(
    State(state): State<WebState>,
    Query(query): Query<AccountOverviewQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if !state.overview_export.authorized(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok()),
    ) {
        return Ok(unauthorized("integration token required"));
    }
    let date = match query
        .date
        .as_deref()
        .map(crate::account_overview::selected_day)
        .transpose()
    {
        Ok(date) => date,
        Err(error) => return Ok(bad_request(error.to_string())),
    };
    if date.is_some_and(|date| date > crate::account_overview::day_start(unix_now_ms())) {
        return Ok(bad_request("future date is unavailable".into()));
    }
    let report = state.overview_export.report(
        &state.account_overview,
        date,
        &state.config.dashboard.overview_alerts,
    )?;
    Ok((NO_STORE, Json(report)).into_response())
}

#[derive(Deserialize)]
struct ExternalViewersRequest {
    viewers: Vec<i64>,
}
async fn save_external_overview_access(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(source_id): Path<String>,
    Json(body): Json<ExternalViewersRequest>,
) -> Result<Response, ApiError> {
    if !user.is_admin() {
        return Ok(forbidden("administrator permission required"));
    }
    let Some(provider) = state
        .external_overviews
        .iter()
        .find(|p| p.owns(&source_id) && p.user_allowed(&user))
    else {
        return Ok(forbidden("external account access is restricted"));
    };
    match provider
        .set_viewers(&state.pool, &source_id, &body.viewers)
        .await
    {
        Ok(()) => Ok((NO_STORE, Json(serde_json::json!({"ok":true}))).into_response()),
        Err(error) => Ok(bad_request(error.to_string())),
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DashboardQuery {
    include_symbols: Option<bool>,
}

/// Browsers need source totals and account-card position counts, not every
/// historical symbol/venue. Full reports remain available without this projection.
fn compact_dashboard_report(report: &mut nav::NavReport) -> BTreeMap<String, usize> {
    fn compact(source: &mut nav::SourceNavReport, counts: &mut BTreeMap<String, usize>) {
        counts.insert(
            source.source_id.clone(),
            source
                .symbols
                .iter()
                .filter(|symbol| {
                    symbol.long_position_value_quote.abs() > 1e-9
                        || symbol.short_position_value_quote.abs() > 1e-9
                })
                .count(),
        );
        source.symbols.clear();
        for leg in &mut source.execution_sources {
            compact(leg, counts);
        }
    }
    let mut counts = BTreeMap::new();
    for source in &mut report.sources {
        compact(source, &mut counts);
    }
    report.aggregate.symbols.clear();
    counts
}

fn apply_dashboard_position_counts(
    accounts: &mut [DashboardAccount],
    counts: &BTreeMap<String, usize>,
) {
    for account in accounts {
        account.open_position_symbol_count = counts.get(&account.source_id).copied();
        apply_dashboard_position_counts(&mut account.execution_sources, counts);
    }
}

async fn dashboard(
    State(state): State<WebState>,
    Query(query): Query<DashboardQuery>,
    Extension(visible): Extension<VisibleSources>,
    Extension(configurable): Extension<ConfigurableSources>,
) -> Result<Response, ApiError> {
    let mut dashboard = state.cache.read().await.report()?.dashboard.clone();
    let aliases = postgres::load_source_aliases(&state.pool).await?;
    dashboard
        .accounts
        .retain(|account| visible.0.contains(&account.source_id));
    for account in &mut dashboard.accounts {
        account.strategy_twap_enabled = state.strategy_twap.mode(&account.source_id);
        account.can_edit_alias = true;
        account.display_alias = aliases.get(&account.source_id).cloned();
        if let Some(alias) = &account.display_alias {
            account.account.clone_from(alias);
        }
        account.access_level = Some(if configurable.0.contains(&account.source_id) {
            "configure"
        } else {
            "view"
        });
    }
    dashboard.report = nav::restrict_report(&dashboard.report, &visible.0);
    for source in &mut dashboard.report.sources {
        if let Some(alias) = aliases.get(&source.source_id) {
            source.account.clone_from(alias);
        }
    }
    let now_ms = unix_now_ms();
    let cumulative = state.cumulative_funding.read().await;
    for account in &mut dashboard.accounts {
        account.cumulative_funding = if state.config.funding_rates.daily_estimates_enabled
            && account.enabled
            && matches!(account.venue.as_str(), "binance-futures" | "okex-futures")
        {
            Some(cumulative_funding::CumulativeFunding::for_dashboard(
                cumulative.get(&account.source_id),
                dashboard.generated_at_us,
            ))
        } else {
            None
        };
        apply_live_account(account, state.live_equity.get(&account.source_id), now_ms);
        if let Some(report) = dashboard
            .report
            .sources
            .iter()
            .find(|r| r.source_id == account.source_id)
        {
            let start = report
                .initial_position_snapshot_ts_us
                .or(report.first_fill_ts_us)
                .unwrap_or(0);
            account.funding =
                state
                    .funding
                    .summary(&account.source_id, start, dashboard.generated_at_us, &[]);
            account.total_nav_before_fee_quote =
                Some(report.totals.nav_change_before_fee_quote + account.funding.income_quote);
            account.total_nav_after_fee_quote =
                Some(report.totals.nav_change_after_fee_quote + account.funding.income_quote);
        }
    }
    managed_accounts::project(&state.config, &mut dashboard, &visible.0);
    managed_accounts::apply_aliases(&mut dashboard, &aliases);
    for account in &mut dashboard.accounts {
        if account.enabled {
            account.recent_day = Some(
                state
                    .recent_day
                    .windows(&state, &account.source_id, &visible.0)
                    .await,
            );
        }
    }
    if query.include_symbols == Some(false) {
        let counts = compact_dashboard_report(&mut dashboard.report);
        apply_dashboard_position_counts(&mut dashboard.accounts, &counts);
    }
    Ok((NO_STORE, Json(dashboard)).into_response())
}

#[derive(Clone, Debug, Serialize)]
struct SymbolsResponse {
    generated_at_us: i64,
    sources: Vec<SourceSymbolsView>,
}

#[derive(Clone, Debug, Serialize)]
struct SourceSymbolsView {
    source_id: String,
    symbols: Vec<SymbolView>,
}

#[derive(Clone, Debug, Serialize)]
struct SymbolView {
    symbol: String,
    venue_code: i16,
    venue: Option<String>,
    first_event_ts_us: Option<i64>,
    first_fill_ts_us: Option<i64>,
    last_fill_ts_us: Option<i64>,
}

async fn list_symbols(
    State(state): State<WebState>,
    Query(query): Query<SymbolsQuery>,
    headers: HeaderMap,
) -> Response {
    let selected_source_ids = parse_csv(query.source_ids.as_deref(), false);
    let user = match load_request_user(&state.pool, &headers).await {
        Ok(user) => user,
        Err(_) => return internal_error(),
    };
    let configured = state
        .config
        .sources
        .iter()
        .map(|source| source.id.clone())
        .collect();
    let visible = match user {
        Some(user) => {
            match manager_source_access(&state.pool, &user, &configured, &state.config).await {
                Ok(access) => access.view,
                Err(_) => return internal_error(),
            }
        }
        None => {
            let mut visible = auth::visible_source_boundary(
                &configured,
                &state.config.dashboard.source_viewers,
                None,
            )
            .difference(&state.config.dashboard.grant_only_sources)
            .cloned()
            .collect();
            crate::managed_accounts::scope_access(&state.config, &mut visible);
            visible
        }
    };
    if selected_source_ids.iter().any(|id| !visible.contains(id)) {
        return forbidden("you are not authorized to view this account");
    }
    let sources = match resolve_visible_sources(&state.config, &selected_source_ids, &visible) {
        Ok(sources) => sources,
        Err(message) => return bad_request(message),
    };
    let source_ids = sources
        .iter()
        .map(|source| source.id.clone())
        .collect::<Vec<_>>();
    let rows = match postgres::load_source_symbols(&state.pool, &source_ids).await {
        Ok(rows) => rows,
        Err(error) => {
            error!(error = %error, "failed to load source symbols");
            return internal_error();
        }
    };
    let (snapshots, strategy_snapshots) = {
        let cache = state.cache.read().await;
        let cache = match cache.report() {
            Ok(report) => report,
            Err(error) => return ApiError(error).into_response(),
        };
        (
            Arc::clone(&cache.position_snapshots),
            Arc::clone(&cache.strategy_position_snapshots),
        )
    };
    (
        NO_STORE,
        Json(SymbolsResponse {
            generated_at_us: unix_now_us(),
            sources: merge_symbol_rows(&sources, rows, &snapshots, &strategy_snapshots),
        }),
    )
        .into_response()
}

fn merge_symbol_rows(
    sources: &[&SourceConfig],
    rows: Vec<postgres::SourceSymbol>,
    snapshots: &nav::SourcePositionSnapshots,
    strategy_snapshots: &nav::SourceStrategyPositionSnapshots,
) -> Vec<SourceSymbolsView> {
    let mut by_source = BTreeMap::<String, BTreeMap<(String, i16), SymbolView>>::new();
    for row in rows {
        by_source
            .entry(row.source_id)
            .or_default()
            .entry((row.symbol.clone(), row.venue_code))
            .or_insert(SymbolView {
                symbol: row.symbol,
                venue_code: row.venue_code,
                venue: Some(row.venue),
                first_event_ts_us: row.first_event_ts_us,
                first_fill_ts_us: row.first_fill_ts_us,
                last_fill_ts_us: row.last_fill_ts_us,
            });
    }
    for source in sources {
        let entries = by_source.entry(source.id.clone()).or_default();
        let anchor_positions = snapshots
            .get(&source.id)
            .map(|snapshot| snapshot.positions.as_slice())
            .unwrap_or_default()
            .iter()
            .map(|position| (position.symbol.as_str(), position.venue_code))
            .chain(
                strategy_snapshots
                    .get(&source.id)
                    .map(|snapshot| snapshot.positions.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .map(|position| (position.symbol.as_str(), position.venue_code)),
            );
        for (symbol, venue_code) in anchor_positions {
            entries
                .entry((symbol.to_string(), venue_code))
                .or_insert_with(|| SymbolView {
                    symbol: symbol.to_string(),
                    venue_code,
                    venue: None,
                    first_event_ts_us: None,
                    first_fill_ts_us: None,
                    last_fill_ts_us: None,
                });
        }
    }
    sources
        .iter()
        .map(|source| SourceSymbolsView {
            source_id: source.id.clone(),
            symbols: by_source
                .remove(&source.id)
                .unwrap_or_default()
                .into_values()
                .collect(),
        })
        .collect()
}

async fn manager_publish_client() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/x-python; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"manager_publish_client.py\"",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        MANAGER_PUBLISH_CLIENT,
    )
}

async fn manager_sdk() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/x-python; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"manager_sdk.py\"",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        MANAGER_PNL_SDK,
    )
}

async fn health(
    State(state): State<WebState>,
    Extension(visible): Extension<VisibleSources>,
) -> impl IntoResponse {
    let cache = state.cache.read().await;
    let (pending_target_archives, pending_target_mirrors, target_persistence_error) =
        state.targets.persistence_status();
    let response = HealthResponse {
        status: if cache.last_refresh_error.is_some() || target_persistence_error {
            "degraded"
        } else if cache.loaded.is_none() {
            "loading"
        } else {
            "ok"
        },
        source_count: crate::managed_accounts::public_ids(&state.config, &visible.0).len(),
        generated_at_us: cache
            .loaded
            .as_ref()
            .map_or(0, |report| report.dashboard.generated_at_us),
        last_attempt_at_us: cache.last_attempt_at_us,
        refresh_interval_secs: state.refresh_interval_secs,
        last_refresh_error: cache.last_refresh_error.clone(),
        pending_target_archives,
        pending_target_mirrors,
        target_persistence_error,
        position_archive_retained_from_us: state.position_archive.retention_floor().0,
        cold_archive: state.position_archive.cold_status(),
    };
    (NO_STORE, Json(response))
}

async fn exchange_nav(
    State(state): State<WebState>,
    Extension(visible): Extension<VisibleSources>,
) -> Result<Response, ApiError> {
    let selected = match resolve_visible_sources(&state.config, &[], &visible.0) {
        Ok(sources) => sources,
        Err(message) => return Ok(bad_request(message)),
    };
    let now_ms = unix_now_ms();
    let raw = selected
        .into_iter()
        .map(|source| exchange_nav_account(source, state.live_equity.get(&source.id), now_ms))
        .collect::<Vec<_>>();
    let mut accounts = raw
        .iter()
        .filter(|a| crate::managed_accounts::parent_id(&state.config, &a.source_id).is_none())
        .cloned()
        .collect::<Vec<_>>();
    for (id, spec) in &state.config.accounts {
        if !visible.0.contains(id) {
            continue;
        }
        let Some(legs) = spec
            .source_ids
            .iter()
            .map(|id| raw.iter().find(|a| &a.source_id == id).cloned())
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let sum = |field: fn(&ExchangeNavAccount) -> Option<f64>| {
            legs.iter()
                .map(field)
                .collect::<Option<Vec<_>>>()
                .map(|v| v.iter().sum())
        };
        accounts.push(ExchangeNavAccount {
            source_id: id.clone(),
            account: spec.name.clone(),
            venue: "spread".into(),
            feed: Some("execution_sources".into()),
            equity_usdt: sum(|a| a.equity_usdt),
            wallet_balance_usdt: sum(|a| a.wallet_balance_usdt),
            unrealized_pnl_usdt: sum(|a| a.unrealized_pnl_usdt),
            available_balance_usdt: sum(|a| a.available_balance_usdt),
            exchange_ts_ms: legs
                .iter()
                .map(|a| a.exchange_ts_ms)
                .collect::<Option<Vec<_>>>()
                .and_then(|v| v.into_iter().min()),
            status: if legs.iter().all(|a| a.status == "ok") {
                "ok"
            } else {
                "unavailable"
            },
            execution_sources: legs,
        });
    }
    let aliases = postgres::load_source_aliases(&state.pool).await?;
    for account in &mut accounts {
        if let Some(alias) = aliases.get(&account.source_id) {
            account.account.clone_from(alias);
        }
    }
    Ok((
        NO_STORE,
        Json(ExchangeNavResponse {
            generated_at_us: unix_now_us(),
            accounts,
        }),
    )
        .into_response())
}

fn apply_live_account(
    account: &mut DashboardAccount,
    reading: Option<LiveAccountReading>,
    now_ms: i64,
) {
    let Some(reading) = reading else {
        return;
    };
    if let Some(snapshot) = reading.equity {
        account.live_equity_usdt = Some(snapshot.equity_usdt);
        account.live_equity_status = Some(live_equity_status(snapshot.ts_ms, now_ms));
    }
    account.unified_account = reading.unified_account;
    account.uni_mmr = reading.uni_mmr;
    account.uni_mmr_status = reading
        .uni_mmr_ts_ms
        .map(|ts_ms| live_equity_status(ts_ms, now_ms));
}

fn exchange_nav_account(
    source: &SourceConfig,
    reading: Option<LiveAccountReading>,
    now_ms: i64,
) -> ExchangeNavAccount {
    let snapshot = reading.as_ref().and_then(|reading| reading.equity.clone());
    let status = snapshot
        .as_ref()
        .map(|snapshot| live_equity_status(snapshot.ts_ms, now_ms))
        .unwrap_or("unavailable");
    ExchangeNavAccount {
        execution_sources: Vec::new(),
        source_id: source.id.clone(),
        account: source.display_name().to_string(),
        venue: source.venue.clone(),
        feed: snapshot.as_ref().map(|snapshot| snapshot.source.clone()),
        equity_usdt: snapshot.as_ref().map(|snapshot| snapshot.equity_usdt),
        wallet_balance_usdt: snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.wallet_balance_usdt),
        unrealized_pnl_usdt: snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.unrealized_pnl_usdt),
        available_balance_usdt: snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.available_balance_usdt),
        exchange_ts_ms: snapshot.as_ref().map(|snapshot| snapshot.ts_ms),
        status,
    }
}

async fn timeline(
    State(state): State<WebState>,
    Query(query): Query<TimelineQuery>,
    Extension(visible): Extension<VisibleSources>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    browser_timeline_response(state, query, true, visible.0, headers).await
}

async fn account_timeline(
    State(state): State<WebState>,
    Query(query): Query<TimelineQuery>,
    Extension(visible): Extension<VisibleSources>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    browser_timeline_response(state, query, false, visible.0, headers).await
}

async fn browser_timeline_response(
    state: WebState,
    query: TimelineQuery,
    allocation: bool,
    visible: BTreeSet<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let protobuf = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|v| v.trim() == timeline_proto::CONTENT_TYPE)
        });
    let view = query.view.unwrap_or_default();
    if query.recent_day {
        if !protobuf || query.symbols.is_some() || query.interval_hours.is_some() {
            return Ok(bad_request(
                "recentDay requires the full-account browser view".into(),
            ));
        }
        return state
            .recent_day
            .response(&state, &query, allocation, &visible)
            .await;
    }
    let snapshot =
        match rebuild_timeline_snapshot_projected(state, query, allocation, visible, protobuf)
            .await?
        {
            Ok(snapshot) => snapshot,
            Err(response) => return Ok(response),
        };
    if !protobuf {
        return Ok((NO_STORE, Json(snapshot)).into_response());
    }
    let bytes = tokio::task::spawn_blocking(move || timeline_proto::encode(&snapshot, view))
        .await
        .context("browser NAV encoding task failed")??;
    Ok((
        NO_STORE,
        [
            (header::CONTENT_TYPE, timeline_proto::CONTENT_TYPE),
            (header::VARY, "Accept"),
        ],
        bytes,
    )
        .into_response())
}

async fn account_pnl_arrow(
    State(state): State<WebState>,
    Query(query): Query<TimelineQuery>,
    Extension(visible): Extension<VisibleSources>,
) -> Result<Response, ApiError> {
    timeline_arrow_response(state, query, false, visible.0).await
}

async fn strategies_pnl_arrow(
    State(state): State<WebState>,
    Query(query): Query<TimelineQuery>,
    Extension(visible): Extension<VisibleSources>,
) -> Result<Response, ApiError> {
    timeline_arrow_response(state, query, true, visible.0).await
}

async fn timeline_arrow_response(
    state: WebState,
    query: TimelineQuery,
    strategy_rows: bool,
    visible_source_ids: BTreeSet<String>,
) -> Result<Response, ApiError> {
    // Row shape must not select the opening inventory. Both exports use the
    // NAV page's effective anchor, including strategy-only opening positions.
    let snapshot = match rebuild_timeline_snapshot(state, query, true, visible_source_ids).await? {
        Ok(snapshot) => snapshot,
        Err(response) => return Ok(response),
    };
    let payload = if strategy_rows {
        encode_strategy_timeline_arrow(&snapshot)?
    } else {
        encode_account_timeline_arrow(&snapshot)?
    };
    let mut response = payload.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.apache.arrow.stream"),
    );
    Ok(response)
}

async fn rebuild_timeline_snapshot(
    state: WebState,
    query: TimelineQuery,
    use_strategy_allocation: bool,
    visible_source_ids: BTreeSet<String>,
) -> Result<std::result::Result<TimelineSnapshot, Response>, ApiError> {
    rebuild_timeline_snapshot_projected(
        state,
        query,
        use_strategy_allocation,
        visible_source_ids,
        false,
    )
    .await
}

fn browser_nav_tick(span_us: i64) -> Option<i64> {
    use crate::kline::{DAY_US, MINUTE_US};
    if span_us > 7 * DAY_US && span_us <= 30 * DAY_US {
        Some(60 * MINUTE_US)
    } else if (6 * DAY_US..=7 * DAY_US).contains(&span_us) {
        Some(30 * MINUTE_US)
    } else {
        None
    }
}

async fn rebuild_timeline_snapshot_projected(
    state: WebState,
    mut query: TimelineQuery,
    use_strategy_allocation: bool,
    visible_source_ids: BTreeSet<String>,
    protobuf: bool,
) -> Result<std::result::Result<TimelineSnapshot, Response>, ApiError> {
    let overlay_only = query.view == Some(timeline_proto::View::Theoretical);
    if overlay_only {
        query.include_theoretical = Some(true);
    }
    let requested_source_ids = parse_csv(query.source_ids.as_deref(), false);
    if requested_source_ids
        .iter()
        .any(|source_id| !visible_source_ids.contains(source_id))
    {
        return Ok(Err(forbidden(
            "you are not authorized to view one or more accounts",
        )));
    }
    if query.start_ms.is_none() && requested_source_ids.len() == 1 {
        query.start_ms = state
            .config
            .accounts
            .get(&requested_source_ids[0])
            .map(|a| a.created_at_us / 1000);
    }
    let selected_source_ids = if requested_source_ids.is_empty() {
        state
            .config
            .sources
            .iter()
            .filter(|s| s.enabled && visible_source_ids.contains(&s.id))
            .map(|s| s.id.clone())
            .collect::<Vec<_>>()
    } else {
        requested_source_ids
    };
    if selected_source_ids.is_empty() {
        return Ok(Err(forbidden("you are not authorized to view any account")));
    }
    let selected_source_ids =
        match crate::managed_accounts::expand(&state.config, &selected_source_ids) {
            Ok(ids) => ids,
            Err(message) => return Ok(Err(bad_request(message))),
        };
    if let Err(message) = resolve_sources(&state.config, &selected_source_ids) {
        return Ok(Err(bad_request(message)));
    }
    let selected_symbols = parse_csv(query.symbols.as_deref(), true);
    let start_ts_us = match query.start_ms {
        Some(value) => match milliseconds_to_microseconds(value, "startMs") {
            Ok(value) => Some(value),
            Err(message) => return Ok(Err(bad_request(message))),
        },
        None => None,
    };
    let end_ts_us = match milliseconds_to_microseconds(
        query.end_ms.unwrap_or_else(|| unix_now_us() / 1_000),
        "endMs",
    ) {
        Ok(value) => value,
        Err(message) => return Ok(Err(bad_request(message))),
    };
    if start_ts_us.is_some_and(|start_ts_us| end_ts_us < start_ts_us) {
        return Ok(Err(bad_request(
            "endMs must be greater than or equal to startMs".to_string(),
        )));
    }

    let started = Instant::now();
    let (nav_timelines, theoretical_fees, data_generated_at_us) = {
        let cache = state.cache.read().await;
        let cache = cache.report()?;
        (
            Arc::clone(&cache.nav_timelines),
            Arc::clone(&cache.theoretical_fees),
            cache.dashboard.generated_at_us,
        )
    };
    let point_limit = if query.interval_hours == Some(4) {
        100_000
    } else {
        10_000
    };
    let max_points = query.max_points.unwrap_or(3_000).clamp(200, point_limit);
    let tick_interval_us = match query.interval_hours {
        None => None,
        Some(4) => Some(4 * 3_600_000_000),
        Some(_) => return Ok(Err(bad_request("intervalHours must be 4".into()))),
    };
    let mut request = nav::NavTimelineRequest {
        start_ts_us,
        end_ts_us,
        selected_source_ids,
        selected_symbols,
        max_points,
        tick_interval_us,
    };
    let (resolved_start, sources) =
        match nav_timelines.resolve_timeline_window(&request, use_strategy_allocation) {
            Ok(window) => window,
            Err(error) if is_timeline_request_error(&error) => {
                return Ok(Err(bad_request(error.to_string())));
            }
            Err(error) => return Err(error.into()),
        };
    let mut theory_max_points = max_points;
    if protobuf && request.tick_interval_us.is_none() {
        let span = end_ts_us.saturating_sub(resolved_start);
        if let Some(tick) = browser_nav_tick(span) {
            request.tick_interval_us = Some(tick);
            // Theory still checks every virtual execution and retains bucket extrema.
            theory_max_points = max_points.min(2 * (span / tick) as usize + 2);
        }
    }
    let overlay_projection = protobuf && overlay_only && request.selected_symbols.is_empty();
    let include_theory =
        request.selected_symbols.is_empty() && query.include_theoretical.unwrap_or(true);
    let as_of = query.warm_as_of_us.unwrap_or_else(unix_now_us);
    let mut windows = crate::theoretical_nav::StrategyWindows::default();
    let models = include_theory.then(|| {
        let models = crate::theoretical_execution::resolve_models(&state.config, &sources)?;
        // Apply per-source switches before enumerating references. Opted-in
        // RapidX sources contribute a single strategy TWAP just like native ones.
        windows = state.strategy_windows(&sources)?;
        let plan = windows.apply(models);
        Ok::<_, anyhow::Error>(
            crate::theoretical_execution::references_for_models(&state.config, &plan.models)
                .into_iter()
                .map(|reference| {
                    let mut comparison = plan.clone();
                    crate::theoretical_execution::select_reference(
                        &mut comparison.models,
                        reference,
                    );
                    comparison
                })
                .collect::<Vec<_>>(),
        )
    });
    let aligned_ends =
        models
            .as_ref()
            .and_then(|v| v.as_ref().ok())
            .map_or_else(Vec::new, |models| {
                models
                    .iter()
                    .map(|m| {
                        crate::theoretical_nav::effective_timeline_end(&m.models, end_ts_us, as_of)
                    })
                    .collect()
            });
    let factual = async {
        let result = if overlay_projection {
            // The browser already has the factual report.
            Ok(Arc::new(nav::NavTimelineReport {
                start_ts_us: resolved_start,
                end_ts_us,
                selected_source_ids: sources.clone(),
                ..Default::default()
            }))
        } else {
            nav_timelines
                .rebuild_available_aligned(
                    request.clone(),
                    use_strategy_allocation,
                    state.klines.clone(),
                    aligned_ends,
                )
                .await
        };
        Ok::<_, anyhow::Error>((result?, started.elapsed().as_millis()))
    };
    let theory = async {
        let theory_started = Instant::now();
        let result = match models {
            Some(Ok(models)) => {
                let mut references = Vec::with_capacity(models.len());
                for comparison in models {
                    let policy = crate::theoretical_nav::TimelineWait::browser(
                        overlay_projection || query.recent_day,
                        &comparison.models,
                    );
                    references.push(
                        crate::theoretical_nav::load_timeline_with_models(
                            theoretical_fees.as_ref().clone(),
                            &state.theoretical_targets,
                            &state.klines,
                            resolved_start,
                            end_ts_us,
                            &sources,
                            theory_max_points,
                            comparison,
                            as_of,
                            policy,
                        )
                        .await
                        .unwrap_or_else(theoretical_timeline_error),
                    );
                }
                references
            }
            Some(Err(error)) => vec![theoretical_timeline_error(error)],
            None if request.selected_symbols.is_empty() && state.klines.enabled() => {
                vec![crate::theoretical_nav::TheoreticalNavTimeline {
                    loading: true,
                    unavailable_reason: Some("理论曲线正在计算".into()),
                    ..Default::default()
                }]
            }
            None => vec![crate::theoretical_nav::TheoreticalNavTimeline::default()],
        };
        Ok::<_, anyhow::Error>((result, theory_started.elapsed().as_millis()))
    };
    let valuations = if query.recent_day {
        // Keep the cache worker sequential even if a valuation fails.
        match factual.await {
            Ok(actual) => theory.await.map(|reference| (actual, reference)),
            Err(error) => Err(error),
        }
    } else {
        tokio::try_join!(factual, theory)
    };
    let ((report, actual_duration_ms), (mut theoretical, theoretical_duration_ms)) =
        match valuations {
            Ok(results) => results,
            Err(error) if is_timeline_request_error(&error) => {
                return Ok(Err(bad_request(error.to_string())));
            }
            Err(error) => return Err(error.into()),
        };

    let mut execution_slippage = Vec::new();
    let mut aligned_totals = BTreeMap::new();
    let mut comparisons = BTreeMap::new();
    // Theoretical NAV models only archived CTA targets, so only CTA strategy
    // ledgers are comparable. Unallocated opening inventory cannot be split.
    let cta_totals = |report: &nav::NavTimelineReport, totals: nav::NavTotals| {
        if report.has_unallocated_opening_inventory() {
            Err("区间内有未分配到策略的期初持仓，无法单独比较 CTA 实际净值".to_string())
        } else {
            Ok(totals)
        }
    };
    for reference in &theoretical {
        let Some(point) = reference.points.last().copied() else {
            execution_slippage.push(crate::execution_slippage::ExecutionSlippage::unavailable(
                report.start_ts_us,
                reference.unavailable_reason.clone().unwrap_or_else(|| {
                    "完整理论净值不可用；需要全部币种及 K 线保留范围内的数据".into()
                }),
            ));
            continue;
        };
        let totals = match aligned_totals.entry(point.ts_us) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let shared = report
                    .aligned_cta_summaries
                    .get(&point.ts_us)
                    .copied()
                    .or_else(|| {
                        (!overlay_projection
                            && report.end_ts_us == point.ts_us
                            && (report.valuation == nav::minute_marks::VALUATION
                                || !nav_timelines.uses_minute_marks(&report.selected_source_ids)))
                        .then_some(report.cta_summary)
                    });
                let totals = match shared {
                    Some(totals) => cta_totals(&report, totals),
                    None => nav_timelines
                        .rebuild_priced(
                            nav::NavTimelineRequest {
                                start_ts_us: Some(report.start_ts_us),
                                end_ts_us: point.ts_us,
                                ..request.clone()
                            },
                            use_strategy_allocation,
                            state.klines.clone(),
                        )
                        .await
                        .map_err(|error| format!("滑点所需的分钟估值暂不可用：{error}"))
                        .and_then(|aligned| {
                            let totals = cta_totals(&aligned, aligned.cta_summary);
                            if use_strategy_allocation
                                && sources.len() == 1
                                && windows.sources().next().is_some()
                            {
                                comparisons.insert(point.ts_us, aligned);
                            }
                            totals
                        }),
                };
                entry.insert(totals)
            }
        };
        execution_slippage.push(match totals {
            Ok(totals) => crate::execution_slippage::ExecutionSlippage::calculate(
                report.start_ts_us,
                *totals,
                point,
            ),
            Err(reason) => crate::execution_slippage::ExecutionSlippage::unavailable(
                report.start_ts_us,
                reason.clone(),
            ),
        });
    }
    strategy_comparison::project(
        &mut theoretical,
        &windows,
        use_strategy_allocation,
        &report,
        &comparisons,
        &nav_timelines,
        &request,
        &state.klines,
    )
    .await;
    drop(comparisons);
    let funding_timelines = nav_timelines;
    let public_rates = state.funding_rates.clone();
    let supported =
        report.selected_source_ids.iter().all(|id| {
            state.config.sources.iter().any(|s| {
                &s.id == id && matches!(s.venue.as_str(), "binance-futures" | "okex-futures")
            })
        });
    let estimated_funding = if overlay_only {
        Default::default()
    } else if supported {
        let estimate_report = report.clone();
        let (cache, estimate_report, symbols) = tokio::task::spawn_blocking(move || {
            let symbols =
                funding_timelines.funding_symbols(&estimate_report, use_strategy_allocation);
            (funding_timelines, estimate_report, symbols)
        })
        .await
        .context("funding symbol projection failed")?;
        let managed = report
            .selected_source_ids
            .iter()
            .any(|id| crate::managed_accounts::parent_id(&state.config, id).is_some());
        let coverage = if managed {
            public_rates.request_priority(&symbols, report.start_ts_us, report.end_ts_us)
        } else {
            public_rates.request(&symbols, report.start_ts_us, report.end_ts_us)
        };
        let factual_funding = state.funding.clone();
        tokio::task::spawn_blocking(move || {
            // An incomplete window/symbol must not discard other available rates.
            let records = cache.estimate_funding_records(
                &estimate_report,
                use_strategy_allocation,
                &coverage.rates,
            )?;
            let mut estimate =
                crate::funding_rates::estimate_timeline(&estimate_report, &coverage, &records);
            if estimate.income_quote.is_some() {
                estimate.reconciliation =
                    factual_funding.reconcile_estimates(&estimate_report, &records.records);
            }
            Ok::<_, anyhow::Error>(estimate)
        })
        .await
        .context("funding estimate task failed")?
        .unwrap_or_else(|error| crate::funding_rates::FundingEstimate {
            unavailable_reason: Some(error.to_string()),
            ..Default::default()
        })
    } else {
        crate::funding_rates::FundingEstimate {
            unavailable_reason: Some(
                "公开资金费估算目前仅支持 Binance USDT / USDC 永续合约".into(),
            ),
            ..Default::default()
        }
    };
    // Keep local statements visible even when public estimates cannot cover the
    // range. These remain account-owned and are never allocated to strategies.
    let funding = if overlay_only {
        Default::default()
    } else {
        state.funding.timeline(&report)
    };
    let generation_duration_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    let reference = theoretical.first();
    info!(
        source_id = sources.first().map(String::as_str).unwrap_or_default(),
        source_count = sources.len(),
        recent_day = query.recent_day,
        strategy_allocation = use_strategy_allocation,
        model = ?reference.and_then(|r| r.execution_model),
        theory_points = reference.map_or(0, |r| r.points.len()),
        theory_strategies = reference.map_or(0, |r| r.strategies.len()),
        theory_loading = theoretical.iter().any(|r| r.loading),
        provisional_windows = reference.map_or(0, |r| r.provisional_window_count),
        theory_missing = reference.map_or(0, |r| r.missing_price_count),
        actual_duration_ms,
        theoretical_duration_ms, generation_duration_ms, "built CTA timeline"
    );

    Ok(Ok(TimelineSnapshot {
        generated_at_us: data_generated_at_us,
        generation_duration_ms,
        report: Arc::unwrap_or_clone(report),
        theoretical,
        execution_slippage,
        funding,
        estimated_funding,
    }))
}

fn theoretical_timeline_error(
    error: anyhow::Error,
) -> crate::theoretical_nav::TheoreticalNavTimeline {
    warn!(%error, "minute-candle theoretical NAV unavailable");
    crate::theoretical_nav::TheoreticalNavTimeline {
        unavailable_reason: Some(
            error
                .downcast_ref::<crate::theoretical_nav::WindowError>()
                .map_or_else(|| "理论分析暂不可用，请稍后重试".into(), |e| e.to_string()),
        ),
        ..Default::default()
    }
}

async fn strategy_pnl(
    State(state): State<WebState>,
    Query(query): Query<StrategyPnlQuery>,
    Extension(visible): Extension<VisibleSources>,
) -> Result<Response, ApiError> {
    if !visible.0.contains(&query.source_id) {
        return Ok(forbidden("you are not authorized to view this account"));
    }
    let request = match parse_strategy_pnl_request(&state.config, query) {
        Ok(request) => request,
        Err(message) => return Ok(bad_request(message)),
    };
    let started = Instant::now();
    let (report, data_generated_at_us) = match rebuild_strategy_pnl_report(&state, request).await {
        Ok(result) => result,
        Err(error) if is_strategy_pnl_request_error(&error) => {
            return Ok(bad_request(error.to_string()));
        }
        Err(error) => return Err(error.into()),
    };
    let payload = encode_strategy_pnl_arrow(&report, data_generated_at_us)?;
    let generation_duration_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    info!(
        generation_duration_ms,
        response_bytes = payload.len(),
        "served raw strategy PnL Arrow stream"
    );

    let mut response = payload.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.apache.arrow.stream"),
    );
    Ok(response)
}

async fn strategy_pnl_summary(
    State(state): State<WebState>,
    Query(query): Query<StrategyPnlQuery>,
    Extension(visible): Extension<VisibleSources>,
) -> Result<Response, ApiError> {
    if !visible.0.contains(&query.source_id) {
        return Ok(forbidden("you are not authorized to view this account"));
    }
    let request = match parse_strategy_pnl_request(&state.config, query) {
        Ok(request) => request,
        Err(message) => return Ok(bad_request(message)),
    };
    let started = Instant::now();
    let (report, data_generated_at_us) = match rebuild_strategy_pnl_report(&state, request).await {
        Ok(result) => result,
        Err(error) if is_strategy_pnl_request_error(&error) => {
            return Ok(bad_request(error.to_string()));
        }
        Err(error) => return Err(error.into()),
    };
    let generation_duration_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    Ok((
        NO_STORE,
        Json(strategy_pnl_summary_from_report(
            report,
            data_generated_at_us,
            generation_duration_ms,
        )),
    )
        .into_response())
}

fn strategy_pnl_summary_from_report(
    report: nav::StrategyPnlReport,
    generated_at_us: i64,
    generation_duration_ms: u64,
) -> StrategyPnlSummary {
    let totals = report.rows.last().map(|row| row.totals).unwrap_or_default();
    StrategyPnlSummary {
        valuation: report.valuation,
        generated_at_us,
        generation_duration_ms,
        source_id: report.source_id,
        account: report.account,
        strategy_name: report.strategy_name,
        start_ts_us: report.start_ts_us,
        end_ts_us: report.end_ts_us,
        totals,
    }
}

fn parse_strategy_pnl_request(
    config: &AppConfig,
    query: StrategyPnlQuery,
) -> std::result::Result<nav::StrategyPnlRequest, String> {
    let source_id = query.source_id.trim().to_string();
    let strategy_name = query.strategy_name.trim().to_string();
    if source_id.is_empty() {
        return Err("sourceId must not be empty".to_string());
    }
    if strategy_name.is_empty() {
        return Err("strategyName must not be empty".to_string());
    }
    resolve_sources(config, &[source_id.clone()])?;
    let start_ts_us = match milliseconds_to_microseconds(query.start_ms, "startMs") {
        Ok(value) => value,
        Err(message) => return Err(message),
    };
    let end_ts_us = match milliseconds_to_microseconds(query.end_ms, "endMs") {
        Ok(value) => value,
        Err(message) => return Err(message),
    };
    if end_ts_us < start_ts_us {
        return Err("endMs must be greater than or equal to startMs".to_string());
    }
    Ok(nav::StrategyPnlRequest {
        source_id,
        strategy_name,
        start_ts_us,
        end_ts_us,
    })
}

async fn rebuild_strategy_pnl_report(
    state: &WebState,
    request: nav::StrategyPnlRequest,
) -> Result<(nav::StrategyPnlReport, i64)> {
    let (timelines, data_generated_at_us) = {
        let cache = state.cache.read().await;
        let cache = cache.report()?;
        (
            Arc::clone(&cache.nav_timelines),
            cache.dashboard.generated_at_us,
        )
    };
    let report = timelines
        .rebuild_strategy_pnl_priced(request, state.klines.clone())
        .await?;
    Ok((report, data_generated_at_us))
}

async fn kline_status(State(state): State<WebState>) -> Response {
    let mut status = serde_json::json!(state.klines.status());
    status["target_history"] = serde_json::json!(state.theoretical_targets.status());
    (NO_STORE, Json(status)).into_response()
}

async fn acquisition_cost(
    State(state): State<WebState>,
    Query(query): Query<AcquisitionCostQuery>,
    Extension(visible): Extension<VisibleSources>,
) -> Result<Response, ApiError> {
    if !state.klines.enabled() {
        return Ok(bad_request("分钟 K 线理论分析未启用".into()));
    }
    let requested_source_ids = parse_csv(query.source_ids.as_deref(), false);
    if requested_source_ids
        .iter()
        .any(|source_id| !visible.0.contains(source_id))
    {
        return Ok(forbidden(
            "you are not authorized to view one or more accounts",
        ));
    }
    let selected_source_ids = if requested_source_ids.is_empty() {
        state
            .config
            .sources
            .iter()
            .filter(|s| s.enabled && visible.0.contains(&s.id))
            .map(|s| s.id.clone())
            .collect::<Vec<_>>()
    } else {
        requested_source_ids
    };
    if selected_source_ids.is_empty() {
        return Ok(forbidden("you are not authorized to view any account"));
    }
    let selected_source_ids =
        match crate::managed_accounts::expand(&state.config, &selected_source_ids) {
            Ok(ids) => ids,
            Err(message) => return Ok(bad_request(message)),
        };
    if let Err(message) = resolve_sources(&state.config, &selected_source_ids) {
        return Ok(bad_request(message));
    }
    let start_received_at_us = match query.start_ms {
        Some(value) => match milliseconds_to_microseconds(value, "startMs") {
            Ok(value) => value,
            Err(message) => return Ok(bad_request(message)),
        },
        None => unix_now_us() - crate::kline::DAY_US,
    };
    let (timelines, fee_rates, theoretical_fees, generated_at_us) = {
        let cache = state.cache.read().await;
        let cache = cache.report()?;
        (
            Arc::clone(&cache.nav_timelines),
            Arc::clone(&cache.fee_rates),
            Arc::clone(&cache.theoretical_fees),
            cache.dashboard.generated_at_us,
        )
    };
    let end_received_at_us = match query.end_ms {
        Some(value) => match milliseconds_to_microseconds(value, "endMs") {
            Ok(value) => value,
            Err(message) => return Ok(bad_request(message)),
        },
        None => generated_at_us,
    };
    if end_received_at_us < start_received_at_us {
        return Ok(bad_request(
            "endMs must be greater than or equal to startMs".to_string(),
        ));
    }
    let strategy_name = query
        .strategy_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(name) = strategy_name
        && let Err(message) = validate_strategy_name(name)
    {
        return Ok(bad_request(message));
    }
    let page = query.page.unwrap_or(1);
    let row_strategy = query
        .row_strategy
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    if let Some(name) = row_strategy
        && let Err(message) = validate_strategy_name(name)
    {
        return Ok(bad_request(message));
    }
    let row_symbol = query
        .row_symbol
        .as_deref()
        .map(str::trim)
        .filter(|symbol| !symbol.is_empty())
        .map(str::to_ascii_uppercase);
    if let Some(symbol) = &row_symbol
        && let Err(message) = strategy_catalog::validate_contract_symbol(symbol)
    {
        return Ok(bad_request(message));
    }
    let page_size = query
        .page_size
        .unwrap_or(crate::acquisition_cost::DEFAULT_PAGE_SIZE);
    if page == 0 || page_size == 0 || page_size > crate::acquisition_cost::MAX_PAGE_SIZE {
        return Ok(bad_request(format!(
            "page must be positive and pageSize must be between 1 and {}",
            crate::acquisition_cost::MAX_PAGE_SIZE
        )));
    }
    if let Err(error) =
        state
            .klines
            .validate_range(start_received_at_us, end_received_at_us, unix_now_us())
    {
        return Ok(bad_request(error.to_string()));
    }
    let started = Instant::now();
    let config = Arc::clone(&state.config)
        .as_ref()
        .clone()
        .with_fee_rates(&fee_rates);
    let history_config = config.clone();
    let history_ids = selected_source_ids.clone();
    let histories = tokio::task::spawn_blocking(move || -> Result<nav::NavSourceHistories> {
        history_config
            .sources
            .iter()
            .filter(|s| s.enabled && history_ids.contains(&s.id))
            .map(|s| {
                Ok((
                    s.id.clone(),
                    timelines.fills_since(s, start_received_at_us)?,
                ))
            })
            .collect()
    })
    .await
    .context("acquisition history load failed")??;
    let mut reports = Vec::new();
    for reference_model in crate::theoretical_execution::references(&config, &selected_source_ids)?
    {
        reports.push(
            crate::acquisition_cost::report_acquisition_cost(
                theoretical_fees.as_ref().clone(),
                &config,
                &state.theoretical_targets,
                &state.klines,
                &histories,
                start_received_at_us,
                end_received_at_us,
                generated_at_us,
                &selected_source_ids,
                strategy_name,
                page,
                page_size,
                row_symbol.as_deref(),
                row_strategy,
                query.row_sort,
                reference_model,
            )
            .await?,
        );
    }
    let generation_duration_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    Ok((
        NO_STORE,
        Json(AcquisitionCostSnapshot {
            generated_at_us,
            generation_duration_ms,
            reports,
        }),
    )
        .into_response())
}

async fn position_updates(
    State(state): State<WebState>,
    Query(query): Query<PositionUpdatesQuery>,
    Extension(visible): Extension<VisibleSources>,
    Extension(user): Extension<AuthUser>,
) -> Result<Response, ApiError> {
    let after = match (query.after_us, query.after_seq) {
        (None, None) => None,
        (Some(after_us), Some(after_seq)) if after_us >= 0 => Some((after_us, after_seq)),
        (Some(_), Some(_)) => {
            return Ok(bad_request("afterUs must not be negative".to_string()));
        }
        _ => {
            return Ok(bad_request(
                "afterUs and afterSeq must be provided together".to_string(),
            ));
        }
    };
    if state.position_archive.retention_floor() > (1, 0)
        && after.is_some_and(|cursor| cursor < state.position_archive.retention_floor())
    {
        return Ok((
            StatusCode::GONE,
            NO_STORE,
            Json(serde_json::json!({
                "error": "该游标已转存离线归档，请从在线保留边界重新读取",
                "retained_from": state.position_archive.retention_floor()
            })),
        )
            .into_response());
    }
    let limit = query.limit.unwrap_or(DEFAULT_POSITION_UPDATE_PAGE_SIZE);
    if limit == 0 || limit > MAX_POSITION_UPDATE_PAGE_SIZE {
        return Ok(bad_request(format!(
            "limit must be between 1 and {MAX_POSITION_UPDATE_PAGE_SIZE}"
        )));
    }
    // Strategy visibility mirrors the catalog list: non-admin users only read
    // updates of strategies they are allowed to see.
    let allowed_strategies = if user.is_admin() {
        None
    } else {
        let visibility = strategy_catalog::list_position_visibility(&state.pool).await?;
        Some(
            visibility
                .iter()
                .filter(|entry| entry.user_can_view(user.user_id))
                .map(|entry| entry.strategy_name.clone())
                .collect::<std::collections::BTreeSet<String>>(),
        )
    };
    let archive = Arc::clone(&state.position_archive);
    let config = state.config.clone();
    let payload = tokio::task::spawn_blocking(move || {
        archive.raw_json_page_for_sources(
            after,
            limit,
            Some(&visible.0),
            allowed_strategies.as_ref(),
            strategy_catalog::OrderTemplateAccess::for_user(&config, &user.username),
        )
    })
    .await
    .context("position update archive read task failed")??;
    let mut response = payload.into_response();
    let headers = response.headers_mut();
    headers.insert(
        "x-cta-archive-retained-from-us",
        HeaderValue::from_str(&state.position_archive.retention_floor().0.to_string()).unwrap(),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    Ok(response)
}

async fn order_config_auth() -> Response {
    (NO_STORE, Json(AuthResponse { ok: true })).into_response()
}

async fn order_config_strategies(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
) -> Result<Response, ApiError> {
    let source = match resolve_order_config_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(response) => return Ok(response),
    };
    let base_url = source.exec_config_url.as_deref().unwrap_or_default();
    let (batch, chase) = tokio::join!(
        state
            .exec_config
            .list_strategies(base_url, ExecutionFamily::BatchExec),
        state
            .exec_config
            .list_strategies(base_url, ExecutionFamily::ChaseExec),
    );
    match (batch, chase) {
        (Ok(mut strategies), Ok(chase)) => {
            strategies.extend(chase);
            strategies.sort();
            strategies.dedup();
            Ok((
                NO_STORE,
                Json(StrategyListResponse {
                    source_id,
                    strategies,
                }),
            )
                .into_response())
        }
        (Err(error), _) | (_, Err(error)) => Ok(exec_config_error_response(&error)),
    }
}

async fn order_config_strategy(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
    Query(query): Query<StrategyQuery>,
) -> Result<Response, ApiError> {
    if let Err(message) = validate_strategy_name(&query.name) {
        return Ok(bad_request(message));
    }
    let source = match resolve_order_config_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(response) => return Ok(response),
    };
    let algorithm = match load_current_binding_parts(&state, &source_id, &query.name).await? {
        Some((_, order, _, _)) => order.order_parameters.algorithm,
        None => return Ok(not_found("strategy binding was not found")),
    };
    match state
        .exec_config
        .load_strategy(
            &source_id,
            source.exec_config_url.as_deref().unwrap_or_default(),
            &query.name,
            algorithm,
        )
        .await
    {
        Ok(strategy) => Ok((NO_STORE, Json(strategy)).into_response()),
        Err(error) => Ok(exec_config_error_response(&error)),
    }
}

async fn save_order_parameters(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
    ConnectInfo(client_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(request): Json<SaveOrderParametersRequest>,
) -> Result<Response, ApiError> {
    let _guard = state.targets.edit(&state.configuration_lock).await;
    if let Err(error) = virtual_accounts::require_independent(&state.pool, &source_id).await {
        return Ok((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: error.to_string(),
            }),
        )
            .into_response());
    }
    if let Err(message) = validate_strategy_name(&request.strategy_name) {
        return Ok(bad_request(message));
    }
    let Some(expected_updated_at_us) = request.expected_updated_at_us else {
        return Ok(bad_request(
            "expected_updated_at_us is required for order parameter updates".to_string(),
        ));
    };
    if expected_updated_at_us <= 0 {
        return Ok(bad_request(
            "expected_updated_at_us must be positive".to_string(),
        ));
    }
    if let Err(message) = request.order_parameters.validate() {
        return Ok(bad_request(message));
    }
    if let Err(message) = require_experimental_algorithm_token(
        &headers,
        request.order_parameters.algorithm.is_experimental(),
    ) {
        return Ok(forbidden(message));
    }
    // Execution parameters may only be written for a strategy that is already
    // bound on this account; binding it in the first place is the gated step.
    let (position, bound_order, overrides, _) =
        match load_current_binding_parts(&state, &source_id, &request.strategy_name).await? {
            Some(parts) => parts,
            None => {
                return Ok(bad_request(
                    "strategy is not bound on this account".to_string(),
                ));
            }
        };
    let bound_algorithm = bound_order.order_parameters.algorithm;
    if request.order_parameters.algorithm.family() != bound_algorithm.family() {
        return Ok(bad_request(
            "order parameter update cannot change the binding execution family".to_string(),
        ));
    }
    let source = match resolve_order_config_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(response) => return Ok(response),
    };
    if let Err(error) = crate::exec_routing::validate_grid_account(
        source,
        &request.order_parameters,
        &BTreeMap::new(),
    ) {
        return Ok(bad_request(error.to_string()));
    }
    if let Err(error) = crate::exec_routing::validate_paced_targets(
        source,
        &request.order_parameters,
        &overrides,
        &position.targets,
    ) {
        return Ok(bad_request(error.to_string()));
    }
    let exec_config_url = source.exec_config_url.as_deref().unwrap_or_default();
    let previous = match state
        .exec_config
        .load_strategy(
            &source_id,
            exec_config_url,
            &request.strategy_name,
            bound_algorithm,
        )
        .await
    {
        Ok(previous) => previous,
        Err(error) => return Ok(exec_config_error_response(&error)),
    };
    if previous.updated_at_us != Some(expected_updated_at_us) {
        return Ok((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: "strategy config changed after it was loaded; reload before saving"
                    .to_string(),
            }),
        )
            .into_response());
    }
    let previous_json = serde_json::to_string(&previous.order_parameters)?;
    let requested_json = serde_json::to_string(&request.order_parameters)?;
    let client_addr = client_addr.ip().to_string();
    let audit_id = postgres::begin_exec_order_config_audit(
        &state.pool,
        &source_id,
        &request.strategy_name,
        &client_addr,
        request.expected_updated_at_us,
        &previous_json,
        &requested_json,
    )
    .await?;

    let mut saved = match state
        .exec_config
        .save_order_parameters(&source_id, exec_config_url, &request)
        .await
    {
        Ok(saved) => saved,
        Err(error) => {
            if let Err(audit_error) = postgres::complete_exec_order_config_audit(
                &state.pool,
                audit_id,
                "failed",
                None,
                Some(error.public_message()),
            )
            .await
            {
                error!(audit_id, error = ?audit_error, "failed to record rejected order config update");
            }
            return Ok(exec_config_error_response(&error));
        }
    };
    saved.target_count = previous.target_count;
    saved.nonzero_target_count = previous.nonzero_target_count;
    if let Err(audit_error) = postgres::complete_exec_order_config_audit(
        &state.pool,
        audit_id,
        "applied",
        saved.updated_at_us,
        None,
    )
    .await
    {
        error!(audit_id, error = ?audit_error, "order config changed but audit completion failed");
    }
    if let Some(updated_at_us) = saved.updated_at_us {
        state
            .reload_notify
            .notify(source, &saved.strategy_name, updated_at_us);
    } else {
        warn!(
            source_id,
            strategy_name = %saved.strategy_name,
            "order-parameter Redis write confirmed without updated_at_us; skip notify"
        );
    }
    info!(
        audit_id,
        source_id,
        strategy_name = request.strategy_name,
        client_addr,
        updated_at_us = saved.updated_at_us,
        "applied Exec order parameter update"
    );
    Ok((NO_STORE, Json(saved)).into_response())
}

/// Admins see every strategy. Other users see a strategy while it keeps open
/// visibility, or when they are its creator, a grant holder, or a publish
/// manager. New strategies are private by default.
#[derive(Serialize)]
struct PositionStrategyCatalogView {
    #[serde(flatten)]
    strategy: strategy_catalog::PositionStrategy,
    can_publish: bool,
}

async fn list_position_strategies(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
) -> Result<Response, ApiError> {
    let strategies = current_position_strategies(&state).await?;
    let visibility = strategy_catalog::list_position_visibility(&state.pool).await?;
    let orders = strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username);
    let strategies: Vec<_> = strategies
        .into_iter()
        .filter_map(|mut strategy| {
            let access = visibility
                .iter()
                .find(|entry| entry.strategy_name == strategy.strategy_name);
            if !user.is_admin() && !access.is_some_and(|entry| entry.user_can_view(user.user_id)) {
                return None;
            }
            let can_publish = user.is_admin()
                || access.is_some_and(|entry| entry.user_can_configure(user.user_id));
            orders.filter_overrides(&mut strategy.symbol_order_strategy_overrides);
            Some(PositionStrategyCatalogView {
                strategy,
                can_publish,
            })
        })
        .collect();
    Ok((NO_STORE, Json(strategies)).into_response())
}

async fn current_position_strategies(
    state: &WebState,
) -> Result<Vec<strategy_catalog::PositionStrategy>> {
    let mut strategies = strategy_catalog::list_position_strategies(&state.pool).await?;
    for strategy in &mut strategies {
        if let Some(current) = state.targets.current(&strategy.strategy_name) {
            if current.updated_at_us > strategy.updated_at_us {
                *strategy = current;
            }
        }
    }
    Ok(strategies)
}

async fn load_current_binding_parts(
    state: &WebState,
    source: &str,
    binding: &str,
) -> Result<
    Option<(
        strategy_catalog::PositionStrategy,
        strategy_catalog::OrderStrategy,
        BTreeMap<String, crate::order_config::OrderParameters>,
        f64,
    )>,
> {
    let Some((mut position, order, mut overrides, shares)) =
        strategy_catalog::load_binding_parts(&state.pool, source, binding).await?
    else {
        return Ok(None);
    };
    if let Some(current) = state.targets.current(&position.strategy_name) {
        if current.updated_at_us > position.updated_at_us {
            if current.symbol_order_strategy_overrides != position.symbol_order_strategy_overrides {
                overrides = strategy_catalog::load_symbol_order_parameters(
                    &state.pool,
                    &current.symbol_order_strategy_overrides,
                )
                .await?;
            }
            position = current;
        }
    }
    Ok(Some((position, order, overrides, shares)))
}

fn position_publish_routes() -> Router<WebState> {
    Router::new()
        .route(
            POSITION_STRATEGY_PUBLISH_PATH,
            get(list_position_strategies).post(save_position_strategy),
        )
        .route(
            POSITION_BATCH_PUBLISH_PATH,
            post(save_position_batch)
                // The literal path wins over /{name}, including for DELETE.
                .delete(|state| delete_position_strategy(state, Path("batch".into()))),
        )
        .route(
            "/api/catalog/position-strategies/{name}",
            delete(delete_position_strategy),
        )
}

async fn save_position_strategy(
    State(state): State<WebState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    user: Option<Extension<AuthUser>>,
    headers: HeaderMap,
    Json(request): Json<SavePositionStrategyRequest>,
) -> Result<Response, ApiError> {
    run_position_publish(
        state,
        peer_addr,
        user,
        headers,
        PublishKind::Single,
        vec![request],
    )
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PublishKind {
    Single,
    Batch,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchPositionRequest {
    strategies: Vec<BatchPosition>,
}

/// Unlike single-strategy creation, a batch must explicitly supply every
/// replacement vector. A typo or missing field must never become a clear.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchPosition {
    strategy_name: String,
    #[serde(deserialize_with = "publication::distinct_map")]
    targets: BTreeMap<String, crate::order_config::TargetPosition>,
    #[serde(default, deserialize_with = "publication::distinct_map")]
    symbol_order_strategy_overrides: BTreeMap<String, String>,
    #[serde(default)]
    paced_twap_minutes: Option<i32>,
}

async fn save_position_batch(
    State(state): State<WebState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    user: Option<Extension<AuthUser>>,
    headers: HeaderMap,
    Json(batch): Json<BatchPositionRequest>,
) -> Result<Response, ApiError> {
    if !(1..=64).contains(&batch.strategies.len()) {
        return Ok(bad_request("batch requires 1 to 64 strategies".into()));
    }
    let requests = batch
        .strategies
        .into_iter()
        .map(|item| SavePositionStrategyRequest {
            strategy_name: item.strategy_name,
            targets: item.targets,
            symbol_order_strategy_overrides: item.symbol_order_strategy_overrides,
            paced_twap_minutes: item.paced_twap_minutes,
        })
        .collect();
    run_position_publish(
        state,
        peer_addr,
        user,
        headers,
        PublishKind::Batch,
        requests,
    )
    .await
}

async fn run_position_publish(
    state: WebState,
    peer_addr: SocketAddr,
    user: Option<Extension<AuthUser>>,
    headers: HeaderMap,
    kind: PublishKind,
    mut requests: Vec<SavePositionStrategyRequest>,
) -> Result<Response, ApiError> {
    let mut names = BTreeSet::new();
    for request in &mut requests {
        if let Err(message) =
            validate_strategy_name(&request.strategy_name).and_then(|_| request.normalize_symbols())
        {
            return Ok(bad_request(message));
        }
        if !names.insert(request.strategy_name.clone()) {
            return Ok(bad_request("duplicate strategy_name in batch".into()));
        }
    }
    let locks = state.publication_locks.clone();
    let configuration = state.configuration_lock.clone();
    let started = Instant::now();
    let count = requests.len();
    locks
        .run_available(configuration, &names, async move {
            let admitted = Instant::now();
            let name = requests[0].strategy_name.clone();
            let result = target_state::publish(state, user, headers, kind, requests).await;
            let status = result
                .as_ref()
                .map_or(StatusCode::INTERNAL_SERVER_ERROR, |r| r.status());
            let queue_ms = admitted.duration_since(started).as_millis() as u64;
            let processing_ms = admitted.elapsed().as_millis() as u64;
            // Routine publishes run continuously; keep INFO for failures and slow requests.
            if status.is_success() && queue_ms + processing_ms < SLOW_POSITION_REQUEST_MS {
                tracing::debug!(strategy_name = %name, strategy_count = count, peer = %peer_addr,
                    queue_ms, processing_ms, status = status.as_u16(),
                    "position strategy request completed");
            } else {
                info!(strategy_name = %name, strategy_count = count, peer = %peer_addr,
                    queue_ms, processing_ms, status = status.as_u16(),
                    "position strategy request completed");
            }
            if let Err(error) = &result {
                error!(strategy_name = %name, error = ?error.0, "position strategy request failed");
            }
            result
        })
        .await
        .unwrap_or_else(|| {
            Ok(Ok((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse {
                    error: "configuration is changing; retry the target update".into(),
                }),
            )
                .into_response()))
        })
        .context("position strategy publish task failed")?
}

async fn delete_position_strategy(
    State(state): State<WebState>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let _configuration_guard = state.targets.edit(&state.configuration_lock).await;
    match strategy_catalog::delete_position_strategy(&state.pool, &name).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT.into_response()),
        Ok(false) => Ok(not_found("position strategy was not found")),
        Err(error) => Ok(catalog_error(error)),
    }
}

async fn list_position_access(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
) -> Result<Response, ApiError> {
    let mut access = strategy_catalog::list_position_access(&state.pool).await?;
    if !user.is_admin() {
        // Grant managers only see the strategies they may configure; admins
        // see every strategy.
        let visibility = strategy_catalog::list_position_visibility(&state.pool).await?;
        access.retain(|view| {
            visibility
                .iter()
                .find(|entry| entry.strategy_name == view.strategy_name)
                .is_some_and(|entry| entry.user_can_configure(user.user_id))
        });
    }
    Ok((NO_STORE, Json(access)).into_response())
}

fn position_publish_token_allowed(
    user: &AuthUser,
    access: &strategy_catalog::PositionAccess,
) -> bool {
    user.is_admin() || access.created_by_user_id == Some(user.user_id)
}

async fn save_position_publish_token(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(name): Path<String>,
    Json(request): Json<strategy_catalog::SavePositionPublishTokenRequest>,
) -> Result<Response, ApiError> {
    let _publication_edit = state.targets.edit(&state.configuration_lock).await;
    let access = match strategy_catalog::load_position_access(&state.pool, &name).await? {
        Some(access) => access,
        None => return Ok(not_found("position strategy was not found")),
    };
    if !position_publish_token_allowed(&user, &access) {
        return Ok(forbidden(
            "only the strategy creator or administrator can manage its publish token",
        ));
    }
    let token = request.publish_token.trim();
    if !token.is_empty()
        && let Err(message) = strategy_catalog::validate_publish_token(token)
    {
        return Ok(bad_request(message));
    }
    // Empty clears the token and restores the legacy open push.
    let hash = if token.is_empty() {
        None
    } else {
        Some(auth::publish_token_hash(token))
    };
    match strategy_catalog::set_position_publish_token(&state.pool, &name, hash).await {
        Ok(true) => {}
        Ok(false) => return Ok(not_found("position strategy was not found")),
        Err(error) => return Ok(catalog_error(error)),
    }
    match strategy_catalog::position_access_view(&state.pool, &name).await {
        Ok(Some(view)) => Ok((NO_STORE, Json(view)).into_response()),
        Ok(None) => Ok(not_found("position strategy was not found")),
        Err(error) => Ok(catalog_error(error)),
    }
}

/// Creator/admin reset: generates a fresh random token, stores its hash, and
/// returns the plaintext once so it can be distributed to the publisher.
async fn reset_position_publish_token(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let _publication_edit = state.targets.edit(&state.configuration_lock).await;
    let access = match strategy_catalog::load_position_access(&state.pool, &name).await? {
        Some(access) => access,
        None => return Ok(not_found("position strategy was not found")),
    };
    if !position_publish_token_allowed(&user, &access) {
        return Ok(forbidden(
            "only the strategy creator or administrator can manage its publish token",
        ));
    }
    let token = auth::generate_publish_token();
    let hash = auth::publish_token_hash(&token);
    match strategy_catalog::set_position_publish_token(&state.pool, &name, Some(hash)).await {
        Ok(true) => {}
        Ok(false) => return Ok(not_found("position strategy was not found")),
        Err(error) => return Ok(catalog_error(error)),
    }
    match strategy_catalog::position_access_view(&state.pool, &name).await {
        Ok(Some(access)) => Ok((
            NO_STORE,
            Json(serde_json::json!({
                "publish_token": token,
                "access": access,
            })),
        )
            .into_response()),
        Ok(None) => Ok(not_found("position strategy was not found")),
        Err(error) => Ok(catalog_error(error)),
    }
}

async fn save_position_managers(
    State(state): State<WebState>,
    Path(name): Path<String>,
    Json(request): Json<strategy_catalog::SavePositionManagersRequest>,
) -> Result<Response, ApiError> {
    let _publication_edit = state.targets.edit(&state.configuration_lock).await;
    match strategy_catalog::set_position_managers(&state.pool, &name, &request.user_ids).await {
        Ok(true) => {}
        Ok(false) => return Ok(not_found("position strategy was not found")),
        Err(error) => return Ok(catalog_error(error)),
    }
    match strategy_catalog::position_access_view(&state.pool, &name).await {
        Ok(Some(view)) => Ok((NO_STORE, Json(view)).into_response()),
        Ok(None) => Ok(not_found("position strategy was not found")),
        Err(error) => Ok(catalog_error(error)),
    }
}

/// Replaces the strategy's per-user grants in one call. Admins may also flip
/// `open_visibility`; delegated grant managers (anyone holding the strategy's
/// configure grant) may edit the grant list but cannot change
/// `open_visibility`.
async fn save_position_grants(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(name): Path<String>,
    Json(request): Json<strategy_catalog::SavePositionGrantsRequest>,
) -> Result<Response, ApiError> {
    let _publication_edit = state.targets.edit(&state.configuration_lock).await;
    let access = match strategy_catalog::load_position_access(&state.pool, &name).await? {
        Some(access) => access,
        None => return Ok(not_found("position strategy was not found")),
    };
    if !user.is_admin() {
        if !access.user_can_manage_grants(user.user_id) {
            return Ok(forbidden(
                "strategy configure permission required to manage grants",
            ));
        }
        if request.open_visibility != access.open_visibility {
            return Ok(forbidden(
                "administrator permission required to change open visibility",
            ));
        }
        // Creators and managers keep implicit configure regardless of the
        // grant list; a grant-based configure holder must keep their own
        // grant or they would lock themselves out.
        let keeps_configure = access.user_can_publish(user.user_id)
            || request.grants.iter().any(|grant| {
                grant.user_id == user.user_id && grant.access_level.trim() == "configure"
            });
        if !keeps_configure {
            return Ok(forbidden("you cannot remove your own configure grant"));
        }
    }
    match strategy_catalog::set_position_grants(
        &state.pool,
        &name,
        &request.grants,
        request.open_visibility,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return Ok(not_found("position strategy was not found")),
        Err(error) => return Ok(catalog_error(error)),
    }
    match strategy_catalog::position_access_view(&state.pool, &name).await {
        Ok(Some(view)) => Ok((NO_STORE, Json(view)).into_response()),
        Ok(None) => Ok(not_found("position strategy was not found")),
        Err(error) => Ok(catalog_error(error)),
    }
}

/// Fallback publish tokens live in PostgreSQL (hashed) and are accepted for
/// every strategy in addition to that strategy's own token.
async fn list_fallback_tokens(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
) -> Result<Response, ApiError> {
    if !user.is_admin() {
        return Ok(forbidden("administrator permission required"));
    }
    Ok((
        NO_STORE,
        Json(auth::list_publish_tokens(&state.pool).await?),
    )
        .into_response())
}

/// Creates a fallback token. When the body omits publish_token a random one is
/// generated; the plaintext is returned once in the response and only its hash
/// is stored.
async fn add_fallback_token(
    State(state): State<WebState>,
    Json(request): Json<auth::AddPublishTokenRequest>,
) -> Result<Response, ApiError> {
    let _publication_edit = state.targets.edit(&state.configuration_lock).await;
    let token = match request
        .publish_token
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(token) => {
            if let Err(message) = strategy_catalog::validate_publish_token(token) {
                return Ok(bad_request(message));
            }
            token.to_string()
        }
        None => auth::generate_publish_token(),
    };
    let view =
        match auth::add_publish_token(&state.pool, &request.note, auth::publish_token_hash(&token))
            .await
        {
            Ok(view) => view,
            Err(error) => return Ok(bad_request(error.to_string())),
        };
    Ok((
        NO_STORE,
        Json(serde_json::json!({
            "token_id": view.token_id,
            "note": view.note,
            "created_at": view.created_at,
            "publish_token": token,
        })),
    )
        .into_response())
}

async fn delete_fallback_token(
    State(state): State<WebState>,
    Path(token_id): Path<i64>,
) -> Result<Response, ApiError> {
    let _publication_edit = state.targets.edit(&state.configuration_lock).await;
    match auth::delete_publish_token(&state.pool, token_id).await? {
        true => Ok(StatusCode::NO_CONTENT.into_response()),
        false => Ok(not_found("publish token was not found")),
    }
}

#[derive(Serialize)]
struct OrderStrategyCatalogView {
    #[serde(flatten)]
    strategy: strategy_catalog::OrderStrategy,
    owner: Option<String>,
    can_configure: bool,
}

async fn list_order_strategies(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
) -> Result<Response, ApiError> {
    let strategies = strategy_catalog::list_order_strategies(&state.pool).await?;
    let owners = strategy_catalog::list_order_strategy_owners(&state.pool).await?;
    let access = strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username);
    let views: Vec<_> = strategies
        .into_iter()
        .filter(|strategy| access.allows(&strategy.strategy_name))
        .map(|strategy| {
            let owner = owners.get(&strategy.strategy_name);
            OrderStrategyCatalogView {
                owner: owner.and_then(|entry| entry.username.clone()),
                can_configure: owner.is_some_and(|entry| entry.can_configure(&user)),
                strategy,
            }
        })
        .collect();
    Ok((NO_STORE, Json(views)).into_response())
}

async fn save_order_strategy(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    headers: HeaderMap,
    Json(request): Json<SaveOrderStrategyRequest>,
) -> Result<Response, ApiError> {
    let access = strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username);
    if !access.allows(&request.strategy_name) {
        return Ok(forbidden("order template is outside your allowed catalog"));
    }
    let _configuration_guard = state.targets.edit(&state.configuration_lock).await;
    let owners = strategy_catalog::list_order_strategy_owners(&state.pool).await?;
    if owners
        .get(&request.strategy_name)
        .is_some_and(|entry| !entry.can_configure(&user))
    {
        return Ok(forbidden(
            "only the order strategy owner or an admin may edit this template",
        ));
    }
    if let Err(message) = require_experimental_algorithm_token(
        &headers,
        request.order_parameters.algorithm.is_experimental(),
    ) {
        return Ok(forbidden(message));
    }
    match strategy_catalog::upsert_order_strategy(
        &state.pool,
        &request,
        unix_now_us(),
        Some(user.user_id),
    )
    .await
    {
        Ok(saved) => {
            virtual_accounts::enqueue_order_followers(&state.pool, &request.strategy_name).await?;
            state.configuration_notify.notify_one();
            let owner = match owners.get(&request.strategy_name) {
                Some(entry) => entry.username.clone(),
                None => Some(user.username),
            };
            Ok((
                NO_STORE,
                Json(OrderStrategyCatalogView {
                    strategy: saved,
                    owner,
                    can_configure: true,
                }),
            )
                .into_response())
        }
        Err(error) => Ok(catalog_error(error)),
    }
}

async fn delete_order_strategy(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let access = strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username);
    if !access.allows(&name) {
        return Ok(not_found("order strategy was not found"));
    }
    let _configuration_guard = state.targets.edit(&state.configuration_lock).await;
    let owners = strategy_catalog::list_order_strategy_owners(&state.pool).await?;
    if owners
        .get(&name)
        .is_some_and(|entry| !entry.can_configure(&user))
    {
        return Ok(forbidden(
            "only the order strategy owner or an admin may delete this template",
        ));
    }
    if current_position_strategies(&state).await?.iter().any(|p| {
        p.symbol_order_strategy_overrides
            .values()
            .any(|order| order == &name)
    }) {
        return Ok(bad_request(
            "order strategy is referenced by a current position target".into(),
        ));
    }
    match strategy_catalog::delete_order_strategy(&state.pool, &name).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT.into_response()),
        Ok(false) => Ok(not_found("order strategy was not found")),
        Err(error) => Ok(catalog_error(error)),
    }
}

fn unix_now_ms() -> i64 {
    unix_now_us() / 1_000
}

fn live_equity_status(snapshot_ts_ms: i64, now_ms: i64) -> &'static str {
    if now_ms.saturating_sub(snapshot_ts_ms).max(0) > 45_000 {
        "stale"
    } else {
        "ok"
    }
}

async fn get_account_funding(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
) -> Response {
    let source = match resolve_order_config_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(response) => return response,
    };
    (
        NO_STORE,
        Json(state.funding.configuration(&state.config, source)),
    )
        .into_response()
}

async fn save_account_funding(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Extension(configurable): Extension<ConfigurableSources>,
    Path(source_id): Path<String>,
    Json(request): Json<crate::funding::SaveFundingSettings>,
) -> Result<Response, ApiError> {
    if !user.is_admin() && !configurable.0.contains(&source_id) {
        return Ok(forbidden("account configure permission required"));
    }
    let source = match resolve_order_config_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(response) => return Ok(response),
    };
    if !(60..=86400).contains(&request.refresh_secs) {
        return Ok(bad_request("funding 拉取间隔必须为 60–86400 秒".into()));
    }
    let mut settings = state.funding.settings(&source_id);
    if request.enabled && !settings.enabled {
        let expected = std::env::var(&state.config.funding.enable_token_env).ok();
        if !crate::funding::enable_token_matches(
            request.enable_token.as_deref(),
            expected.as_deref(),
        ) {
            return Ok(forbidden("funding 启用 token 无效或主机尚未配置 token"));
        }
        if let Err(error) = state.funding.verify_enable(&state.config, source).await {
            return Ok(bad_request(format!(
                "funding 未开启：固定 IP 或账户 REST 测试失败：{error}"
            )));
        }
        settings.verified_at_us = Some(crate::kline::now_us());
        settings.verified_local_ip = state.config.funding.local_ip.map(|ip| ip.to_string());
        settings.verified_public_ip = state.config.funding.public_ip.map(|ip| ip.to_string());
    }
    settings.enabled = request.enabled;
    settings.refresh_secs = request.refresh_secs;
    state
        .funding
        .save_settings(&state.pool, &source_id, settings)
        .await?;
    info!(
        source_id,
        user_id = user.user_id,
        enabled = request.enabled,
        refresh_secs = request.refresh_secs,
        "account funding settings updated"
    );
    Ok((
        NO_STORE,
        Json(state.funding.configuration(&state.config, source)),
    )
        .into_response())
}

async fn get_account_studio(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(source_id): Path<String>,
) -> Result<Response, ApiError> {
    let access = strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username);
    if let Some(account) = state.config.accounts.get(&source_id) {
        let mut execution_sources = Vec::new();
        for id in &account.source_ids {
            execution_sources.push(
                access
                    .account_studio(strategy_catalog::load_account_studio(&state.pool, id).await?),
            );
        }
        return Ok((
            NO_STORE,
            Json(
                serde_json::json!({"source_id": source_id, "execution_sources": execution_sources}),
            ),
        )
            .into_response());
    }
    if let Err(response) = resolve_order_config_source(&state.config, &source_id) {
        return Ok(response);
    }
    match strategy_catalog::load_account_studio(&state.pool, &source_id).await {
        Ok(studio) => Ok((NO_STORE, Json(access.account_studio(studio))).into_response()),
        Err(error) => Ok(catalog_error(error)),
    }
}

async fn get_account_shares_history(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
    Query(query): Query<crate::shares_history::HistoryQuery>,
) -> Result<Response, ApiError> {
    if let Err(error) = query.validate() {
        return Ok(bad_request(error.to_string()));
    }
    let source_ids = if let Some(account) = state.config.accounts.get(&source_id) {
        account.source_ids.clone()
    } else {
        if let Err(response) = resolve_order_config_source(&state.config, &source_id) {
            return Ok(response);
        }
        vec![source_id]
    };
    Ok((
        NO_STORE,
        Json(crate::shares_history::list(&state.pool, &source_ids, &query).await?),
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveAccountAliasRequest {
    alias: Option<String>,
}

async fn save_account_alias(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Extension(visible): Extension<VisibleSources>,
    Path(source_id): Path<String>,
    Json(request): Json<SaveAccountAliasRequest>,
) -> Result<Response, ApiError> {
    if !visible.0.contains(&source_id) {
        return Ok(forbidden("you are not authorized to view this account"));
    }
    let default_name = if let Some(account) = state.config.accounts.get(&source_id) {
        account.name.as_str()
    } else if let Some(source) = state.config.sources.iter().find(|s| s.id == source_id) {
        source.display_name()
    } else {
        return Ok(not_found("account was not found"));
    };
    let alias = match postgres::normalize_source_alias(request.alias.as_deref()) {
        Ok(alias) => alias,
        Err(error) => return Ok(bad_request(error.to_string())),
    };
    if state.config.accounts.contains_key(&source_id) {
        postgres::save_managed_account_alias(&state.pool, &source_id, alias.as_deref()).await?;
    } else {
        postgres::save_source_alias(&state.pool, &source_id, alias.as_deref()).await?;
    }
    info!(
        source_id,
        user_id = user.user_id,
        "account display alias updated"
    );
    Ok((
        NO_STORE,
        Json(serde_json::json!({
            "source_id": source_id,
            "account": alias.as_deref().unwrap_or_else(|| default_name),
            "display_alias": alias,
        })),
    )
        .into_response())
}

async fn get_account_exec_order_rate_limits(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
) -> Result<Response, ApiError> {
    let source = match resolve_order_config_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(response) => return Ok(response),
    };
    match state
        .redis_runtime
        .load_exec_order_rate_limits(source)
        .await
    {
        Ok(limits) => Ok((NO_STORE, Json(limits)).into_response()),
        Err(error) => {
            error!(
                source_id,
                error = %error,
                "account Exec order rate limits read failed"
            );
            Ok(runtime_redis_error_response())
        }
    }
}

async fn save_account_exec_order_rate_limits(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
    Json(request): Json<SaveExecOrderRateLimitsRequest>,
) -> Result<Response, ApiError> {
    let source = match resolve_order_config_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(response) => return Ok(response),
    };
    let limit_per_min = match validate_exec_order_rate_limit(
        "exec_order_rate_limit_per_min",
        request.exec_order_rate_limit_per_min,
    ) {
        Ok(value) => value,
        Err(message) => return Ok(bad_request(message)),
    };
    let limit_10s = match validate_exec_order_rate_limit(
        "exec_order_rate_limit_10s",
        request.exec_order_rate_limit_10s,
    ) {
        Ok(value) => value,
        Err(message) => return Ok(bad_request(message)),
    };
    match state
        .redis_runtime
        .save_exec_order_rate_limits(source, limit_per_min, limit_10s)
        .await
    {
        Ok(limits) => {
            info!(
                source_id,
                exec_order_rate_limit_per_min = limits.exec_order_rate_limit_per_min,
                exec_order_rate_limit_10s = limits.exec_order_rate_limit_10s,
                "account Exec order rate limits saved"
            );
            Ok((NO_STORE, Json(limits)).into_response())
        }
        Err(error) => {
            error!(
                source_id,
                error = %error,
                "account Exec order rate limits save failed"
            );
            Ok(runtime_redis_error_response())
        }
    }
}

/// Grant lists are managed by admins and by the account's configure
/// holders; a view-only grant does not expose who else is authorized.
async fn list_account_grants(
    State(state): State<WebState>,
    Extension(configurable): Extension<ConfigurableSources>,
    Path(source_id): Path<String>,
) -> Result<Response, ApiError> {
    if !configurable.0.contains(&source_id) {
        return Ok(forbidden(
            "account configure permission required to view grants",
        ));
    }
    let ids = state
        .config
        .accounts
        .get(&source_id)
        .map(|a| a.source_ids.clone())
        .unwrap_or_else(|| vec![source_id.clone()]);
    let mut grants = auth::list_source_grants(&state.pool, &ids[0]).await?;
    for id in ids.iter().skip(1) {
        let next = auth::list_source_grants(&state.pool, id).await?;
        grants.retain_mut(|grant| {
            if let Some(other) = next.iter().find(|g| g.user_id == grant.user_id) {
                if other.access_level != "configure" {
                    grant.access_level = "view".into();
                }
                true
            } else {
                false
            }
        });
    }
    Ok((NO_STORE, Json(grants)).into_response())
}

/// Replaces all grants on the account. The PUT middleware already requires
/// the source's configure grant, so delegated managers reach this handler.
/// A non-admin manager must keep their own configure grant, otherwise they
/// would lock themselves out of the account they manage.
async fn save_account_grants(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Extension(mut configurable): Extension<ConfigurableSources>,
    Path(source_id): Path<String>,
    Json(request): Json<auth::SetSourceGrantsRequest>,
) -> Result<Response, ApiError> {
    if !user.is_admin()
        && !request
            .grants
            .iter()
            .any(|grant| grant.user_id == user.user_id && grant.access_level.trim() == "configure")
    {
        return Ok(forbidden("you cannot remove your own configure grant"));
    }
    let configured = state
        .config
        .sources
        .iter()
        .map(|source| source.id.clone())
        .collect();
    let source_ids = state
        .config
        .accounts
        .get(&source_id)
        .map_or(std::slice::from_ref(&source_id), |account| {
            &account.source_ids
        });
    let _publication_edit = if source_ids
        .iter()
        .any(|id| state.config.dashboard.grant_only_sources.contains(id))
    {
        let edit = state.targets.edit(&state.configuration_lock).await;
        configurable.0 = manager_source_access(&state.pool, &user, &configured, &state.config)
            .await?
            .configure;
        Some(edit)
    } else {
        None
    };
    if !configurable.0.contains(&source_id) {
        return Ok(forbidden("account configure permission required"));
    }
    if let Err(error) =
        auth::set_account_source_grants(&state.pool, source_ids, &request.grants, &configured).await
    {
        return Ok(bad_request(error.to_string()));
    }
    list_account_grants(State(state), Extension(configurable), Path(source_id)).await
}

async fn save_account_estimated_fee_rate(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(source_id): Path<String>,
    Json(request): Json<SaveEstimatedFeeRateRequest>,
) -> Result<Response, ApiError> {
    let _publication_edit = state.targets.edit(&state.configuration_lock).await;
    if let Err(response) = resolve_order_config_source(&state.config, &source_id) {
        return Ok(response);
    }
    if let Err(error) = strategy_catalog::validate_estimated_fee_rate(request.estimated_fee_rate) {
        return Ok(bad_request(error));
    }
    match postgres::save_estimated_fee_rate(&state.pool, &source_id, request.estimated_fee_rate)
        .await
    {
        Ok(()) => {
            info!(
                source_id,
                estimated_fee_rate = request.estimated_fee_rate,
                "account estimated fee rate updated"
            );
            state.dashboard_reload.notify_one();
            let access =
                strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username);
            match strategy_catalog::load_account_studio(&state.pool, &source_id).await {
                Ok(studio) => Ok((NO_STORE, Json(access.account_studio(studio))).into_response()),
                Err(error) => Ok(catalog_error(error)),
            }
        }
        Err(error) => {
            error!(
                source_id,
                estimated_fee_rate = request.estimated_fee_rate,
                error = %error,
                "account estimated fee rate update failed"
            );
            Ok(catalog_error(error))
        }
    }
}

async fn save_account_fee_rates(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(source_id): Path<String>,
    Json(request): Json<SaveFeeRatesRequest>,
) -> Result<Response, ApiError> {
    let _publication_edit = state.targets.edit(&state.configuration_lock).await;
    if let Err(response) = resolve_order_config_source(&state.config, &source_id) {
        return Ok(response);
    }
    if let Err(error) =
        strategy_catalog::validate_account_fee_rates(request.maker_fee_rate, request.taker_fee_rate)
    {
        return Ok(bad_request(error));
    }
    let rates = FeeRates {
        by_quote: Default::default(),
        maker: request.maker_fee_rate,
        taker: request.taker_fee_rate,
    };
    let theoretical_twap_fee_rate = match strategy_catalog::resolve_theoretical_twap_fee_rate(
        rates.maker,
        rates.taker,
        request.theoretical_twap_fee_rate,
    ) {
        Ok(value) => value,
        Err(error) => return Ok(bad_request(error)),
    };
    if let Some(overrides) = &request.quote_fee_rates {
        if let Err(error) = crate::config::validate_quote_fee_rates(overrides) {
            return Ok(bad_request(error.to_string()));
        }
    }
    match postgres::save_fee_rates(
        &state.pool,
        &source_id,
        &rates,
        theoretical_twap_fee_rate,
        request.quote_fee_rates.as_ref(),
    )
    .await
    {
        Ok(()) => {
            info!(
                source_id,
                maker_fee_rate = rates.maker,
                taker_fee_rate = rates.taker,
                theoretical_twap_fee_rate,
                "account fee rates updated"
            );
            state.dashboard_reload.notify_one();
            let access =
                strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username);
            match strategy_catalog::load_account_studio(&state.pool, &source_id).await {
                Ok(studio) => Ok((NO_STORE, Json(access.account_studio(studio))).into_response()),
                Err(error) => Ok(catalog_error(error)),
            }
        }
        Err(error) => {
            error!(
                source_id,
                maker_fee_rate = rates.maker,
                taker_fee_rate = rates.taker,
                theoretical_twap_fee_rate,
                error = %error,
                "account fee rate update failed"
            );
            Ok(catalog_error(error))
        }
    }
}

fn spawn_funding_collectors(state: &WebState) {
    for source in state.config.sources.iter().filter(|source| source.enabled) {
        let source = source.clone();
        let config = state.config.clone();
        let cache = state.cache.clone();
        let pool = state.pool.clone();
        let funding = state.funding.clone();
        let mut settings = funding.subscribe(&source.id);
        tokio::spawn(async move {
            loop {
                let current = settings.borrow_and_update().clone();
                if !current.enabled {
                    if settings.changed().await.is_err() {
                        break;
                    }
                    continue;
                }
                let history = cache
                    .read()
                    .await
                    .report()
                    .ok()
                    .and_then(|report| report.nav_histories.get(&source.id).cloned());
                let symbols = tokio::task::spawn_blocking(move || {
                    crate::analysis::run(|| {
                        history
                            .map(|history| history.funding_symbols())
                            .unwrap_or_default()
                    })
                })
                .await
                .unwrap_or_default();
                // A disabled switch cancels pending budget waits and HTTP work.
                // SQL transactions roll back on cancellation; stored income stays.
                let result = tokio::select! {
                    biased;
                    changed = settings.changed() => { if changed.is_err() { break; } continue; }
                    result = funding.poll(&pool, &config, &source, &symbols) => result,
                };
                let delay = match result {
                    Ok(true) => Duration::from_secs(1),
                    Ok(false) => Duration::from_secs(current.refresh_secs),
                    Err(error) => {
                        funding.failed(&source.id, &error);
                        warn!(source_id = %source.id, error = %error, "funding collection failed; stored income retained");
                        Duration::from_secs(current.refresh_secs)
                    }
                };
                tokio::select! {
                    biased;
                    changed = settings.changed() => { if changed.is_err() { break; } }
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        });
    }
}

async fn refresh_dashboard_cache(state: &WebState) -> Result<()> {
    let _refresh = state.dashboard_refresh.lock().await;
    let attempted_at_us = unix_now_us();
    let previous = {
        let mut cache = state.cache.write().await;
        cache.last_attempt_at_us = attempted_at_us;
        cache.previous()
    };
    let build = build_dashboard(
        &state.config,
        &state.pool,
        state.refresh_interval_secs,
        &state.live_equity,
        &state.nav_history_store,
        previous,
    )
    .await;
    if let Ok(build) = &build {
        info!(
            source_count = build.dashboard.report.source_count,
            fill_count = build.dashboard.report.aggregate.totals.fill_count,
            duration_ms = build.dashboard.generation_duration_ms,
            "refreshed CTA dashboard"
        );
        if let Some(path) = state.config.monitor.manager_ledger_path.clone() {
            // The Exec RocksDB fill scan started after `attempted_at_us`.
            let snapshot = crate::manager_ledger::ManagerLedgerSnapshot {
                schema_version: crate::manager_ledger::SCHEMA_VERSION,
                generated_at_us: unix_now_us(),
                history_through_us: attempted_at_us,
                sources: build.nav_timelines.ledger_positions(),
            };
            match tokio::task::spawn_blocking(move || snapshot.write_atomic(&path)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => warn!(error = ?error, "failed to write Manager ledger snapshot"),
                Err(error) => warn!(error = ?error, "Manager ledger snapshot task failed"),
            }
        }
    }
    state.cache.write().await.complete(build)?;
    state.recent_day.dashboard_updated();
    Ok(())
}

#[derive(Debug, Deserialize)]
struct ContractLeverageQuery {
    symbol: Option<String>,
}

async fn get_account_exchange_fee_rates(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
    Query(query): Query<ContractLeverageQuery>,
) -> Result<Response, ApiError> {
    let source = match resolve_order_config_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(response) => return Ok(response),
    };
    let symbol = match crate::order_config::normalize_exec_symbol(
        query.symbol.as_deref().unwrap_or_default(),
    ) {
        Ok(symbol) => symbol,
        Err(error) => return Ok(bad_request(error)),
    };
    if symbol.is_empty() {
        return Ok(bad_request("symbol is required".to_string()));
    }
    if let Err(error) = strategy_catalog::validate_contract_symbol(&symbol) {
        return Ok(bad_request(error));
    }
    match crate::exchange_leverage::get_exchange_fee_rates(source, &symbol).await {
        Ok(result) => {
            info!(
                source_id,
                symbol = %result.symbol,
                vip_tier = ?result.vip_tier,
                maker_fee_rate = result.maker_fee_rate,
                taker_fee_rate = result.taker_fee_rate,
                account_endpoint = %result.account_endpoint,
                commission_endpoint = %result.commission_endpoint,
                "account exchange fee rates queried"
            );
            Ok((NO_STORE, Json(result)).into_response())
        }
        Err(error) => {
            error!(
                source_id,
                symbol = %symbol,
                error = %format!("{error:#}"),
                "account exchange fee rate query failed"
            );
            Ok((
                StatusCode::BAD_GATEWAY,
                Json(ErrorResponse {
                    error: format!("{error:#}"),
                }),
            )
                .into_response())
        }
    }
}

// These account-scoped routes use auth_middleware's login/configure checks.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveBfusdAutoRequest {
    enabled: bool,
    interval_secs: u64,
    round_cap_usdt: f64,
    trigger_usdt: f64,
    reserve_usdt: f64,
}

fn bfusd_source<'a>(
    config: &'a AppConfig,
    source_id: &str,
) -> std::result::Result<&'a SourceConfig, Response> {
    if config.accounts.contains_key(source_id) {
        return Err(bad_request(
            "select an execution source within this account to configure risk, fees or routing"
                .into(),
        ));
    }
    let Some(source) = config.sources.iter().find(|source| source.id == source_id) else {
        return Err(not_found("account not found"));
    };
    if !source.enabled || source.venue != "binance-futures" {
        return Err(bad_request(
            "automatic earn requires an enabled Binance futures account".to_owned(),
        ));
    }
    Ok(source)
}

fn bfusd_error(error: anyhow::Error) -> Response {
    let message = format!("{error:#}");
    let status = if message.contains("interval must")
        || message.contains("round cap must")
        || message.contains("trigger must")
        || message.contains("reserve must")
        || message.contains("disabled or paused")
    {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::BAD_GATEWAY
    };
    (status, Json(ErrorResponse { error: message })).into_response()
}

async fn get_account_bnb(State(state): State<WebState>, Path(source_id): Path<String>) -> Response {
    if let Err(response) = bfusd_source(&state.config, &source_id) {
        return response;
    }
    (NO_STORE, Json(state.bnb.status(&source_id).await)).into_response()
}
async fn save_account_bnb(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
    Json(settings): Json<crate::bnb_auto::Settings>,
) -> Response {
    let source = match bfusd_source(&state.config, &source_id) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if let Err(e) = settings.validate() {
        return bad_request(e.to_string());
    }
    match state.bnb.save(source, settings).await {
        Ok(s) => (NO_STORE, Json(s)).into_response(),
        Err(e) => bfusd_error(e),
    }
}
async fn run_account_bnb(State(state): State<WebState>, Path(source_id): Path<String>) -> Response {
    bnb_run_response(&state, &source_id, false).await
}
async fn preview_account_bnb(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
) -> Response {
    bnb_run_response(&state, &source_id, true).await
}
async fn bnb_run_response(state: &WebState, source_id: &str, preview: bool) -> Response {
    let source = match bfusd_source(&state.config, source_id) {
        Ok(s) => s,
        Err(r) => return r,
    };
    match state.bnb.run(source, preview).await {
        Ok(result) => (NO_STORE, Json(serde_json::json!({"result":result}))).into_response(),
        Err(e) => bfusd_error(e),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BnbAcknowledgeRequest {
    pending_at_ms: u64,
    exchange_outcome_verified: bool,
}
async fn acknowledge_account_bnb(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
    Json(request): Json<BnbAcknowledgeRequest>,
) -> Response {
    let source = match bfusd_source(&state.config, &source_id) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !request.exchange_outcome_verified {
        return bad_request("先核对交易所记录、待处理订单和余额".into());
    }
    match state.bnb.acknowledge(source, request.pending_at_ms).await {
        Ok(s) => (NO_STORE, Json(s)).into_response(),
        Err(e) => bfusd_error(e),
    }
}

async fn get_account_bfusd_auto(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
) -> Response {
    if let Err(response) = bfusd_source(&state.config, &source_id) {
        return response;
    }
    (NO_STORE, Json(state.auto_earn.status(&source_id).await)).into_response()
}

async fn save_account_bfusd_auto(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
    Json(request): Json<SaveBfusdAutoRequest>,
) -> Response {
    if let Err(response) = bfusd_source(&state.config, &source_id) {
        return response;
    }
    let settings = BfusdAccountSettings {
        enabled: request.enabled,
        interval_secs: request.interval_secs,
        round_cap_usdt: request.round_cap_usdt,
        trigger_usdt: request.trigger_usdt,
        reserve_usdt: request.reserve_usdt,
        paused: false,
    };
    match state.auto_earn.save(&source_id, settings).await {
        Ok(status) => (NO_STORE, Json(status)).into_response(),
        Err(error) => bfusd_error(error),
    }
}

async fn run_account_bfusd_auto(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
) -> Response {
    let source = match bfusd_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(response) => return response,
    };
    match state.auto_earn.run(source, true).await {
        Ok(result) => (NO_STORE, Json(serde_json::json!({"result": result}))).into_response(),
        Err(error) => bfusd_error(error),
    }
}

async fn resume_account_bfusd_auto(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
) -> Response {
    if let Err(response) = bfusd_source(&state.config, &source_id) {
        return response;
    }
    match state.auto_earn.resume(&source_id).await {
        Ok(status) => (NO_STORE, Json(status)).into_response(),
        Err(error) => bfusd_error(error),
    }
}

async fn get_account_symbol_contract_leverage(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
    Query(query): Query<ContractLeverageQuery>,
) -> Result<Response, ApiError> {
    let source = match resolve_order_config_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(response) => return Ok(response),
    };
    let symbol = match crate::order_config::normalize_exec_symbol(
        query.symbol.as_deref().unwrap_or_default(),
    ) {
        Ok(symbol) => symbol,
        Err(error) => return Ok(bad_request(error)),
    };
    if symbol.is_empty() {
        return Ok(bad_request("symbol is required".to_string()));
    }
    if let Err(error) = strategy_catalog::validate_contract_symbol(&symbol) {
        return Ok(bad_request(error));
    }
    match crate::exchange_leverage::get_symbol_contract_leverage(source, &symbol).await {
        Ok(mut result) => {
            match strategy_catalog::load_symbol_contract_leverage(&state.pool, &source_id, &symbol)
                .await
            {
                Ok(recorded) => result.recorded_contract_leverage = recorded,
                Err(error) => {
                    warn!(
                        source_id,
                        symbol = %symbol,
                        error = %error,
                        "exchange contract leverage queried, but local catalog read failed"
                    );
                }
            }
            info!(
                source_id,
                symbol = %result.symbol,
                contract_leverage = result.contract_leverage,
                recorded_contract_leverage = result.recorded_contract_leverage,
                endpoint = %result.endpoint,
                "account symbol contract leverage queried from exchange"
            );
            Ok((NO_STORE, Json(result)).into_response())
        }
        Err(error) => {
            error!(
                source_id,
                symbol = %symbol,
                error = %format!("{error:#}"),
                "account symbol contract leverage query failed"
            );
            Ok((
                StatusCode::BAD_GATEWAY,
                Json(ErrorResponse {
                    error: format!("{error:#}"),
                }),
            )
                .into_response())
        }
    }
}

async fn save_account_symbol_contract_leverage(
    State(state): State<WebState>,
    Path(source_id): Path<String>,
    Json(mut request): Json<SaveSymbolContractLeverageRequest>,
) -> Result<Response, ApiError> {
    let source = match resolve_order_config_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(response) => return Ok(response),
    };
    request.symbol = match crate::order_config::normalize_exec_symbol(&request.symbol) {
        Ok(symbol) => symbol,
        Err(error) => return Ok(bad_request(error)),
    };
    if let Err(error) = strategy_catalog::validate_contract_symbol(&request.symbol) {
        return Ok(bad_request(error));
    }
    if let Err(error) = strategy_catalog::validate_contract_leverage(request.contract_leverage) {
        return Ok(bad_request(error));
    }
    match crate::exchange_leverage::set_symbol_contract_leverage(source, &request).await {
        Ok(result) => {
            if let Err(error) = strategy_catalog::save_symbol_contract_leverage(
                &state.pool,
                &source_id,
                &request,
                unix_now_us(),
            )
            .await
            {
                warn!(
                    source_id,
                    symbol = %request.symbol,
                    contract_leverage = request.contract_leverage,
                    error = %error,
                    "exchange contract leverage set, but local catalog write failed"
                );
            }
            info!(
                source_id,
                symbol = %result.symbol,
                contract_leverage = result.contract_leverage,
                endpoint = %result.endpoint,
                "account symbol contract leverage set on exchange"
            );
            Ok((NO_STORE, Json(result)).into_response())
        }
        Err(error) => {
            error!(
                source_id,
                symbol = %request.symbol,
                contract_leverage = request.contract_leverage,
                error = %format!("{error:#}"),
                "account symbol contract leverage set failed"
            );
            Ok((
                StatusCode::BAD_GATEWAY,
                Json(ErrorResponse {
                    error: format!("{error:#}"),
                }),
            )
                .into_response())
        }
    }
}

async fn save_account_binding(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(source_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<SaveBindingRequest>,
) -> Result<Response, ApiError> {
    let access = strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username);
    if !access.allows(&request.order_strategy_name) {
        return Ok(forbidden("order template is outside your allowed catalog"));
    }
    let _configuration_guard = state.targets.edit(&state.configuration_lock).await;
    let source = match resolve_order_config_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(response) => return Ok(response),
    };
    let existing = load_current_binding_parts(&state, &source_id, &request.binding_name).await?;
    let order_strategies = strategy_catalog::list_order_strategies(&state.pool).await?;
    let selected_order = order_strategies
        .iter()
        .find(|strategy| strategy.strategy_name == request.order_strategy_name);
    if let Some(order) = selected_order {
        if let Err(error) = crate::exec_routing::validate_grid_account(
            source,
            &order.order_parameters,
            &BTreeMap::new(),
        ) {
            return Ok(bad_request(error.to_string()));
        }
    }
    let enables_experimental = experimental_binding_change_requires_token(
        selected_order
            .as_ref()
            .map(|strategy| strategy.order_parameters.algorithm),
        &request.order_strategy_name,
        existing
            .as_ref()
            .map(|(_, order, _, _)| order.strategy_name.as_str()),
        existing.as_ref().map(|(_, _, _, shares)| *shares),
        request.shares,
    );
    if let Err(message) = require_experimental_algorithm_token(&headers, enables_experimental) {
        return Ok(forbidden(message));
    }
    if let Some((position, _, _, _)) = &existing {
        // An existing binding may be edited (order strategy, shares) or
        // deleted, but it cannot be re-pointed at another position strategy;
        // delete it and create a fresh binding for that.
        if position.strategy_name != request.position_strategy_name {
            return Ok(bad_request(
                "an existing binding cannot change its position strategy; delete it first"
                    .to_string(),
            ));
        }
    } else if !user.is_admin()
        && !user_can_configure_position_strategy(
            &state.pool,
            &user,
            &request.position_strategy_name,
        )
        .await?
    {
        return Ok(forbidden(
            "strategy configure permission required to bind this position strategy",
        ));
    }
    if let Some(position) = current_position_strategies(&state)
        .await?
        .into_iter()
        .find(|position| position.strategy_name == request.position_strategy_name)
    {
        if let Some(order) = selected_order {
            if request.shares > 0.0
                && let Err(error) = crate::exec_routing::validate_dynamic_paced(
                    position.paced_twap_minutes,
                    &order.order_parameters,
                )
            {
                return Ok(bad_request(error.to_string()));
            }
            let overrides = position
                .symbol_order_strategy_overrides
                .iter()
                .filter_map(|(symbol, name)| {
                    order_strategies
                        .iter()
                        .find(|candidate| &candidate.strategy_name == name)
                        .map(|candidate| (symbol.clone(), candidate.order_parameters.clone()))
                })
                .collect();
            if let Err(error) = crate::exec_routing::validate_paced_targets(
                source,
                &order.order_parameters,
                &overrides,
                &position.targets,
            ) {
                return Ok(bad_request(error.to_string()));
            }
            if let Err(error) = crate::exec_routing::validate_grid_account(
                source,
                &order.order_parameters,
                &overrides,
            ) {
                return Ok(bad_request(error.to_string()));
            }
        }
        if request.shares > 0.0
            && let Err(error) = state
                .redis_runtime
                .validate_cta_targets(&source_id, &position.targets)
        {
            return Ok(bad_request(error.to_string()));
        }
        for symbol in position
            .targets
            .keys()
            .chain(position.symbol_order_strategy_overrides.keys())
        {
            if let Err(error) = crate::exec_routing::validate_target_symbol(source, symbol) {
                return Ok(bad_request(error.to_string()));
            }
        }
    }
    let updated_at_us = unix_now_us();
    let studio = match strategy_catalog::save_binding(
        &state.pool,
        &source_id,
        &request,
        updated_at_us,
        Some(&user),
    )
    .await
    {
        Ok(studio) => studio,
        Err(error) => return Ok(catalog_error(error)),
    };
    if request.shares == 0.0
        && let Err(failure) =
            stop_binding(&state, &source_id, &request.binding_name, updated_at_us).await
    {
        return Ok(publish_failure_response(failure));
    }
    Ok((NO_STORE, Json(access.account_studio(studio))).into_response())
}

async fn save_account_binding_shares(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path((source_id, binding_name)): Path<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<SaveBindingSharesRequest>,
) -> Result<Response, ApiError> {
    let _configuration_guard = state.targets.edit(&state.configuration_lock).await;
    let source = match resolve_order_config_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(response) => return Ok(response),
    };
    let existing = load_current_binding_parts(&state, &source_id, &binding_name).await?;
    if request.shares > 0.0
        && let Some((position, _, _, _)) = &existing
    {
        if let Err(error) = state
            .redis_runtime
            .validate_cta_targets(&source_id, &position.targets)
        {
            return Ok(bad_request(error.to_string()));
        }
        for symbol in position
            .targets
            .keys()
            .chain(position.symbol_order_strategy_overrides.keys())
        {
            if let Err(error) = crate::exec_routing::validate_target_symbol(source, symbol) {
                return Ok(bad_request(error.to_string()));
            }
        }
    }
    let enables_experimental = existing.as_ref().is_some_and(|(_, order, _, shares)| {
        experimental_binding_change_requires_token(
            Some(order.order_parameters.algorithm),
            &order.strategy_name,
            Some(&order.strategy_name),
            Some(*shares),
            request.shares,
        )
    });
    if let Err(message) = require_experimental_algorithm_token(&headers, enables_experimental) {
        return Ok(forbidden(message));
    }
    let updated_at_us = unix_now_us();
    let studio = match strategy_catalog::save_binding_shares(
        &state.pool,
        &source_id,
        &binding_name,
        &request,
        updated_at_us,
        Some(&user),
    )
    .await
    {
        Ok(studio) => studio,
        Err(error) => return Ok(catalog_error(error)),
    };
    let access = strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username);
    let studio = access.account_studio(studio);
    if request.shares > 0.0 {
        return Ok((NO_STORE, Json(studio)).into_response());
    }

    if let Err(failure) = stop_binding(&state, &source_id, &binding_name, updated_at_us).await {
        return Ok(publish_failure_response(failure));
    }
    Ok((NO_STORE, Json(studio)).into_response())
}

async fn delete_account_binding(
    State(state): State<WebState>,
    Path((source_id, binding_name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let _configuration_guard = state.targets.edit(&state.configuration_lock).await;
    match strategy_catalog::delete_binding(&state.pool, &source_id, &binding_name).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT.into_response()),
        Ok(false) => Ok(not_found("binding was not found")),
        Err(error) => Ok(catalog_error(error)),
    }
}

async fn publish_account_binding(
    State(state): State<WebState>,
    Path((source_id, binding_name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let _configuration_guard = state.targets.edit(&state.configuration_lock).await;
    if !virtual_accounts::pending(&state.pool, &source_id)
        .await?
        .is_empty()
    {
        state.configuration_notify.notify_one();
        return Ok((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: "configuration synchronization is pending; automatic retry scheduled"
                    .to_string(),
            }),
        )
            .into_response());
    }
    let shares = load_current_binding_parts(&state, &source_id, &binding_name)
        .await?
        .map(|loaded| loaded.3);
    if shares == Some(0.0) {
        return match stop_binding(&state, &source_id, &binding_name, unix_now_us()).await {
            Ok(published) => Ok((NO_STORE, Json(published)).into_response()),
            Err(error) => Ok(publish_failure_response(error)),
        };
    }
    let source = match resolve_publish_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(error) => return Ok(publish_failure_response(error)),
    };
    let projection = if source.target_proxy.is_some() && shares.is_some() {
        match archive_configuration_binding(&state, &source_id, &binding_name).await {
            Ok(projection) => projection,
            Err(error) => {
                return Ok((
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(ErrorResponse {
                        error: error.to_string(),
                    }),
                )
                    .into_response());
            }
        }
    } else {
        None
    };
    match publish_binding_with_projection(&state, &source_id, &binding_name, projection.as_ref())
        .await
    {
        Ok(published) => Ok((NO_STORE, Json(published)).into_response()),
        Err(error) => Ok(publish_failure_response(error)),
    }
}

async fn preview_account_binding_targets(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path((source_id, binding_name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let _guard = state.configuration_lock.read().await;
    let source = match resolve_publish_source(&state.config, &source_id) {
        Ok(source) => source,
        Err(error) => return Ok(publish_failure_response(error)),
    };
    let Some((position, order, overrides, shares)) =
        load_current_binding_parts(&state, &source_id, &binding_name).await?
    else {
        return Ok(not_found("binding was not found"));
    };
    if !user.is_admin()
        && !strategy_catalog::load_position_access(&state.pool, &position.strategy_name)
            .await?
            .is_some_and(|access| access.user_can_view(user.user_id))
    {
        return Ok(forbidden(
            "strategy view permission required to preview targets",
        ));
    }
    let projection = match state
        .redis_runtime
        .project_targets(source, &position.targets, shares)
    {
        Ok(projection) => projection,
        Err(error) => {
            return Ok((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse {
                    error: error.to_string(),
                }),
            )
                .into_response());
        }
    };
    let targets = projection.as_ref().map_or_else(
        || strategy_catalog::scale_targets(&position.targets, shares),
        |p| p.targets.clone(),
    );
    if let Err(message) = strategy_catalog::validate_targets(&targets) {
        return Ok(bad_request(message));
    }
    let overrides = projection
        .as_ref()
        .map_or_else(|| overrides.clone(), |p| p.remap(&overrides));
    let runtime_targets = crate::redis_runtime::filter_runtime_target_signals(
        &order.order_parameters,
        &overrides,
        &targets,
    );
    let mut template_overrides = projection.as_ref().map_or_else(
        || position.symbol_order_strategy_overrides.clone(),
        |p| p.remap(&position.symbol_order_strategy_overrides),
    );
    strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username)
        .filter_overrides(&mut template_overrides);
    Ok((
        NO_STORE,
        Json(serde_json::json!({
            "source_id": source_id, "binding_name": binding_name, "shares": shares,
            "proxy_enabled": source.target_proxy.is_some(), "projection": projection,
            "targets": runtime_targets,
            "symbol_order_strategy_overrides": template_overrides,
            "paced_twap_minutes": position.paced_twap_minutes,
        })),
    )
        .into_response())
}

/// A user may newly bind a position strategy only when they hold its
/// configure grant (or publish-manage it); existing bindings stay editable
/// with just the account-level configure grant checked by the middleware.
async fn user_can_configure_position_strategy(
    pool: &PgPool,
    user: &AuthUser,
    strategy_name: &str,
) -> Result<bool, ApiError> {
    let Some(access) = strategy_catalog::load_position_access(pool, strategy_name).await? else {
        return Ok(false);
    };
    Ok(access.user_can_configure(user.user_id))
}

struct PublishFailure {
    status: StatusCode,
    message: String,
}

async fn stop_binding(
    state: &WebState,
    source_id: &str,
    binding_name: &str,
    updated_at_us: i64,
) -> std::result::Result<OrderStrategyView, PublishFailure> {
    // Keep the strategy in Exec and publish zero under its original name so
    // close fills remain attributable instead of becoming SYSTEM_POSITION_CLOSE.
    let loaded = load_current_binding_parts(&state, source_id, binding_name)
        .await
        .map_err(|error| PublishFailure {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!(
                "shares were saved as zero, but the binding could not be loaded: {error}"
            ),
        })?
        .ok_or_else(|| PublishFailure {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "shares were saved as zero, but the binding disappeared".to_string(),
        })?;
    let position = loaded.0;
    let mut archived_account =
        crate::position_archive::published_account(source_id, binding_name, 0.0);
    let source = resolve_publish_source(&state.config, source_id)?;
    archived_account.target_projection = state
        .redis_runtime
        .project_targets(source, &position.targets, 0.0)
        .map_err(|error| PublishFailure {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: error.to_string(),
        })?;
    let projection = archived_account.target_projection.clone();
    let archived_fees = postgres::load_theoretical_twap_fee_rate(&state.pool, source_id)
        .await
        .map_err(|error| PublishFailure {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("load stop archive fee: {error}"),
        })?;
    archived_account.set_theoretical_fees(archived_fees);
    let factual_positions = load_factual_position(state, source_id, binding_name)
        .await
        .into_iter()
        .collect();
    let archive = state.position_archive.clone();
    tokio::task::spawn_blocking(move || archive.append(updated_at_us, &position, factual_positions, vec![archived_account]))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result)
        .map_err(|error| {
            error!(
                source_id,
                binding_name,
                error = %error,
                "binding stopped but stop event archive write failed before zero target publish"
            );
            PublishFailure {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: "shares were saved as zero, but the stop event archive failed; the zero target was not published, retry the stop or manual publish".to_string(),
            }
        })?;
    let published = publish_binding_with_projection(state, source_id, binding_name, projection.as_ref())
        .await
        .map_err(|mut failure| {
            failure.message = format!(
                "shares were saved as zero, but the zero target publish failed: {}; retry the stop or manual publish",
                failure.message
            );
            failure
        })?;
    info!(
        source_id,
        binding_name, "binding stopped with an attributed zero target"
    );
    Ok(published)
}

async fn publish_binding_with_projection(
    state: &WebState,
    source_id: &str,
    binding_name: &str,
    frozen: Option<&crate::target_proxy::TargetProjection>,
) -> std::result::Result<OrderStrategyView, PublishFailure> {
    let source = match resolve_publish_source(&state.config, source_id) {
        Ok(source) => source,
        Err(error) => return Err(error),
    };
    let loaded = load_current_binding_parts(&state, source_id, binding_name)
        .await
        .map_err(|error| PublishFailure {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: error.to_string(),
        })?;
    let Some((position, order, symbol_order_parameters, shares)) = loaded else {
        return Err(PublishFailure {
            status: StatusCode::NOT_FOUND,
            message: "binding was not found".to_string(),
        });
    };
    for symbol in position
        .targets
        .keys()
        .chain(symbol_order_parameters.keys())
    {
        crate::exec_routing::validate_target_symbol(source, symbol).map_err(|error| {
            PublishFailure {
                status: StatusCode::BAD_REQUEST,
                message: error.to_string(),
            }
        })?;
    }
    let fresh = if frozen.is_none() {
        state
            .redis_runtime
            .project_targets(source, &position.targets, shares)
            .map_err(|error| PublishFailure {
                status: StatusCode::SERVICE_UNAVAILABLE,
                message: error.to_string(),
            })?
    } else {
        None
    };
    let projection = frozen.or(fresh.as_ref());
    let targets = projection.map_or_else(
        || strategy_catalog::scale_targets(&position.targets, shares),
        |p| p.targets.clone(),
    );
    let symbol_order_parameters = projection.map_or_else(
        || symbol_order_parameters.clone(),
        |p| p.remap(&symbol_order_parameters),
    );
    strategy_catalog::validate_targets(&targets).map_err(|message| PublishFailure {
        status: StatusCode::BAD_REQUEST,
        message,
    })?;
    if let Some(projection) = projection {
        if !projection.filtered.is_empty() {
            tracing::debug!(source_id, binding_name, filtered = ?projection.filtered, "account target projection selected its owned markets");
        }
    }
    if source.is_paper() {
        // The archive written by the caller is the paper account's whole
        // execution input; there is no Exec Redis to deliver to.
        return Ok(OrderStrategyView {
            source_id: source_id.to_owned(),
            strategy_name: binding_name.to_owned(),
            order_parameters: order.order_parameters.clone(),
            symbol_overrides: BTreeMap::new(),
            updated_at_us: None,
            target_count: targets.len(),
            nonzero_target_count: targets.values().filter(|t| t.qty != 0.0).count(),
        });
    }
    state
        .redis_runtime
        .validate_cta_targets(source_id, &targets)
        .map_err(|error| PublishFailure {
            status: StatusCode::BAD_REQUEST,
            message: error.to_string(),
        })?;
    state.account_modes.check(source, &targets)?;
    if let Some(projection) = projection {
        projection
            .ensure_fresh(unix_now_us())
            .map_err(|error| PublishFailure {
                status: StatusCode::SERVICE_UNAVAILABLE,
                message: error.to_string(),
            })?;
    }
    let write = crate::redis_runtime::StrategyWrite {
        source,
        strategy_name: binding_name,
        order_parameters: &order.order_parameters,
        symbol_order_parameters: &symbol_order_parameters,
        targets: &targets,
        projection: None,
        // A stop closes with the bound template instead of a long schedule.
        paced_twap_minutes: position.paced_twap_minutes.filter(|_| shares > 0.0),
    };
    let published = async {
        let plan = state.redis_runtime.prepare_publication(vec![write])?;
        let mut views = state.redis_runtime.publish_prepared(plan).await?;
        views.pop().context("missing Exec write confirmation")
    }
    .await
    .map_err(|error| {
        let message = error.to_string();
        let status = if message.contains("reserved")
            || message.contains("removal already requested")
            || message.contains("already claimed")
            || message.contains("still present")
            || message.contains("must be")
            || message.contains("invalid")
        {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::BAD_GATEWAY
        };
        PublishFailure { status, message }
    })?;
    if let Some(updated_at_us) = published.updated_at_us {
        state
            .reload_notify
            .notify(source, &published.strategy_name, updated_at_us);
    } else {
        warn!(
            source_id,
            strategy_name = %published.strategy_name,
            "Redis write confirmed without updated_at_us; skip notify and keep 30s poll fallback"
        );
    }
    Ok(published)
}

fn targets_require_trading_account_mode(
    targets: &BTreeMap<String, crate::order_config::TargetPosition>,
) -> bool {
    targets.values().any(|target| target.qty != 0.0)
}

fn resolve_publish_source<'a>(
    config: &'a AppConfig,
    source_id: &str,
) -> std::result::Result<&'a SourceConfig, PublishFailure> {
    let Some(source) = config.sources.iter().find(|source| source.id == source_id) else {
        return Err(PublishFailure {
            status: StatusCode::BAD_REQUEST,
            message: format!("unknown source_id: {source_id}"),
        });
    };
    if !source.enabled {
        return Err(PublishFailure {
            status: StatusCode::BAD_REQUEST,
            message: format!("source_id is disabled: {source_id}"),
        });
    }
    // Paper targets are archived for theoretical NAV and never reach an Exec.
    if source.exec_config_url.is_none() && !source.is_paper() {
        return Err(PublishFailure {
            status: StatusCode::NOT_FOUND,
            message: "order configuration is unavailable for this source".to_string(),
        });
    }
    Ok(source)
}

fn publish_failure_response(error: PublishFailure) -> Response {
    (
        error.status,
        Json(ErrorResponse {
            error: error.message,
        }),
    )
        .into_response()
}

async fn load_factual_position(
    state: &WebState,
    source_id: &str,
    strategy_name: &str,
) -> Option<SourceFactualPositions> {
    let source = state
        .config
        .sources
        .iter()
        .find(|source| source.id == source_id && source.enabled)?;
    let viz_url = source.exec_viz_origin()?;
    match state
        .viz_snapshot
        .load_strategy_positions(source_id, viz_url, strategy_name)
        .await
    {
        Ok(positions) => Some(positions),
        Err(error) => {
            warn!(
                source_id,
                strategy_name,
                error = %error,
                "Exec Viz snapshot factual positions unavailable"
            );
            None
        }
    }
}

fn catalog_error(error: anyhow::Error) -> Response {
    let message = error.to_string();
    let status = if message.contains("following a virtual")
        || message.contains("still pending")
        || message.contains("still has followers")
        || message.contains("still referenced")
        || message.contains("reference cycle")
        || message.contains("conflicts across virtual")
        || message.contains("duplicate child virtual")
        || message.contains("duplicate binding")
        || message.contains("must contain")
        || message.contains("exceeds")
        || message.contains("cannot")
        || message.contains("unknown")
        || message.contains("invalid")
        || message.contains("must be")
        || message.contains("violates")
    {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    (status, Json(ErrorResponse { error: message })).into_response()
}

fn unauthorized(message: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(ErrorResponse {
            error: message.to_string(),
        }),
    )
        .into_response()
}

fn forbidden(message: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorResponse {
            error: message.to_string(),
        }),
    )
        .into_response()
}

fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse {
            error: "internal server error".to_string(),
        }),
    )
        .into_response()
}

fn runtime_redis_error_response() -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(ErrorResponse {
            error: "Exec runtime Redis is unavailable".to_string(),
        }),
    )
        .into_response()
}

fn not_found(message: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse {
            error: message.to_string(),
        }),
    )
        .into_response()
}

fn resolve_order_config_source<'a>(
    config: &'a AppConfig,
    source_id: &str,
) -> std::result::Result<&'a SourceConfig, Response> {
    let Some(source) = config.sources.iter().find(|source| source.id == source_id) else {
        return Err(bad_request(format!("unknown source_id: {source_id}")));
    };
    if !source.enabled {
        return Err(bad_request(format!("source_id is disabled: {source_id}")));
    }
    if source.exec_config_url.is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: "order configuration is unavailable for this source".to_string(),
            }),
        )
            .into_response());
    }
    Ok(source)
}

fn validate_exec_order_rate_limit(field: &str, value: i64) -> std::result::Result<i32, String> {
    i32::try_from(value)
        .ok()
        .filter(|value| *value >= 0)
        .ok_or_else(|| format!("{field} must be an integer in 0..={}", i32::MAX))
}

fn exec_config_error_response(error: &ExecConfigError) -> Response {
    let status = match error.status() {
        Some(StatusCode::BAD_REQUEST) => StatusCode::BAD_REQUEST,
        Some(StatusCode::UNAUTHORIZED) => StatusCode::BAD_GATEWAY,
        Some(StatusCode::NOT_FOUND) => StatusCode::NOT_FOUND,
        Some(StatusCode::CONFLICT) => StatusCode::CONFLICT,
        Some(StatusCode::SERVICE_UNAVAILABLE) => StatusCode::BAD_GATEWAY,
        _ => StatusCode::BAD_GATEWAY,
    };
    let message = if status == StatusCode::BAD_GATEWAY {
        "Exec Config service is unavailable".to_string()
    } else {
        error.public_message().to_string()
    };
    (status, Json(ErrorResponse { error: message })).into_response()
}

fn parse_csv(value: Option<&str>, uppercase: bool) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            if uppercase {
                value.to_ascii_uppercase()
            } else {
                value.to_string()
            }
        })
        .collect()
}

fn resolve_sources<'a>(
    config: &'a AppConfig,
    selected_source_ids: &[String],
) -> std::result::Result<Vec<&'a SourceConfig>, String> {
    let expanded = crate::managed_accounts::expand(config, selected_source_ids)?;
    let requested = expanded
        .iter()
        .map(String::as_str)
        .collect::<std::collections::BTreeSet<_>>();
    if requested.len() != expanded.len() {
        return Err("sourceIds must not contain duplicates".to_string());
    }
    for source_id in &requested {
        let Some(source) = config.sources.iter().find(|source| source.id == *source_id) else {
            return Err(format!("sourceIds contains an unknown source: {source_id}"));
        };
        if !source.enabled {
            return Err(format!("sourceIds contains a disabled source: {source_id}"));
        }
    }
    let selected = config
        .sources
        .iter()
        .filter(|source| {
            source.enabled && (requested.is_empty() || requested.contains(source.id.as_str()))
        })
        .collect::<Vec<_>>();
    if selected.is_empty() {
        return Err("sourceIds selects no enabled sources".to_string());
    }
    Ok(selected)
}

fn resolve_visible_sources<'a>(
    config: &'a AppConfig,
    selected_source_ids: &[String],
    visible_source_ids: &BTreeSet<String>,
) -> std::result::Result<Vec<&'a SourceConfig>, String> {
    if selected_source_ids.is_empty() {
        return Ok(config
            .sources
            .iter()
            .filter(|source| source.enabled && visible_source_ids.contains(&source.id))
            .collect());
    }
    if selected_source_ids
        .iter()
        .any(|source_id| !visible_source_ids.contains(source_id))
    {
        return Err("you are not authorized to view one or more accounts".to_string());
    }
    resolve_sources(config, selected_source_ids)
}

fn milliseconds_to_microseconds(value: i64, field: &str) -> std::result::Result<i64, String> {
    if value < 0 {
        return Err(format!("{field} must not be negative"));
    }
    value
        .checked_mul(1_000)
        .ok_or_else(|| format!("{field} is too large"))
}

const PNL_ARROW_BATCH_ROWS: usize = 65_536;
const TIMELINE_ARROW_SCHEMA_VERSION: &str = "1";

fn timeline_arrow_metadata(snapshot: &TimelineSnapshot, dataset: &str) -> HashMap<String, String> {
    HashMap::from([
        ("compression".to_string(), "zstd".to_string()),
        (
            "estimated_funding".to_string(),
            serde_json::json!({
                "loading": snapshot.estimated_funding.loading,
                "unavailable_reason": snapshot.estimated_funding.unavailable_reason,
                "synced_through_ts_us": snapshot.estimated_funding.synced_through_ts_us,
                "income_quote": snapshot.estimated_funding.income_quote,
                "income_by_asset": snapshot.estimated_funding.income_by_asset,
                "boundary_fill_count": snapshot.estimated_funding.boundary_fill_count,
            })
            .to_string(),
        ),
        ("dataset".to_string(), dataset.to_string()),
        (
            "execution_slippage".to_string(),
            serde_json::to_string(&snapshot.execution_slippage).unwrap(),
        ),
        (
            "funding".to_string(),
            serde_json::to_string(&snapshot.funding.summary).unwrap(),
        ),
        (
            "end_ts_us".to_string(),
            snapshot.report.end_ts_us.to_string(),
        ),
        (
            "generated_at_us".to_string(),
            snapshot.generated_at_us.to_string(),
        ),
        (
            "schema_version".to_string(),
            TIMELINE_ARROW_SCHEMA_VERSION.to_string(),
        ),
        (
            "selected_source_ids".to_string(),
            snapshot.report.selected_source_ids.join(","),
        ),
        (
            "selected_symbols".to_string(),
            snapshot.report.selected_symbols.join(","),
        ),
        (
            "start_ts_us".to_string(),
            snapshot.report.start_ts_us.to_string(),
        ),
        (
            "valuation".to_string(),
            snapshot.report.valuation.to_string(),
        ),
    ])
}

fn timeline_totals_fields() -> Vec<Field> {
    vec![
        Field::new("fill_count", DataType::UInt64, false),
        Field::new("volume_quote", DataType::Float64, false),
        Field::new("maker_fill_count", DataType::UInt64, false),
        Field::new("maker_volume_quote", DataType::Float64, false),
        Field::new("taker_fill_count", DataType::UInt64, false),
        Field::new("taker_volume_quote", DataType::Float64, false),
        Field::new("unknown_liquidity_fill_count", DataType::UInt64, false),
        Field::new("unknown_liquidity_volume_quote", DataType::Float64, false),
        Field::new("realized_pnl_before_fee_quote", DataType::Float64, false),
        Field::new("estimated_trading_fee_quote", DataType::Float64, false),
        Field::new("realized_pnl_after_fee_quote", DataType::Float64, false),
        Field::new("floating_pnl_quote", DataType::Float64, false),
        Field::new("nav_change_before_fee_quote", DataType::Float64, false),
        Field::new("nav_change_after_fee_quote", DataType::Float64, false),
    ]
}

fn timeline_totals_arrays<'a>(
    totals: impl IntoIterator<Item = &'a nav::NavTotals>,
) -> Vec<ArrayRef> {
    let totals = totals.into_iter().collect::<Vec<_>>();
    vec![
        Arc::new(UInt64Array::from(
            totals
                .iter()
                .map(|value| value.fill_count)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            totals
                .iter()
                .map(|value| value.volume_quote)
                .collect::<Vec<_>>(),
        )),
        Arc::new(UInt64Array::from(
            totals
                .iter()
                .map(|value| value.maker_fill_count)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            totals
                .iter()
                .map(|value| value.maker_volume_quote)
                .collect::<Vec<_>>(),
        )),
        Arc::new(UInt64Array::from(
            totals
                .iter()
                .map(|value| value.taker_fill_count)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            totals
                .iter()
                .map(|value| value.taker_volume_quote)
                .collect::<Vec<_>>(),
        )),
        Arc::new(UInt64Array::from(
            totals
                .iter()
                .map(|value| value.unknown_liquidity_fill_count)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            totals
                .iter()
                .map(|value| value.unknown_liquidity_volume_quote)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            totals
                .iter()
                .map(|value| value.realized_pnl_before_fee_quote)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            totals
                .iter()
                .map(|value| value.estimated_trading_fee_quote)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            totals
                .iter()
                .map(|value| value.realized_pnl_after_fee_quote)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            totals
                .iter()
                .map(|value| value.floating_pnl_quote)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            totals
                .iter()
                .map(|value| value.nav_change_before_fee_quote)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            totals
                .iter()
                .map(|value| value.nav_change_after_fee_quote)
                .collect::<Vec<_>>(),
        )),
    ]
}

fn arrow_write_options() -> Result<IpcWriteOptions> {
    IpcWriteOptions::default()
        .try_with_compression(Some(CompressionType::ZSTD))?
        .try_with_compression_level(Some(3))
        .map_err(Into::into)
}

fn estimated_funding_fields() -> [Field; 3] {
    [
        "estimated_funding_income_quote",
        "estimated_total_nav_before_fee_quote",
        "estimated_total_nav_after_fee_quote",
    ]
    .map(|name| Field::new(name, DataType::Float64, true))
}

fn estimated_funding_arrays<'a>(
    points: impl Iterator<Item = Option<&'a crate::funding::FundingNavPoint>>,
) -> Vec<ArrayRef> {
    let points: Vec<_> = points.collect();
    (0..3)
        .map(|column| {
            Arc::new(Float64Array::from(
                points
                    .iter()
                    .map(|point| {
                        point.map(|p| match column {
                            0 => p.funding_income_quote,
                            1 => p.total_nav_before_fee_quote,
                            _ => p.total_nav_after_fee_quote,
                        })
                    })
                    .collect::<Vec<_>>(),
            )) as ArrayRef
        })
        .collect()
}

fn encode_account_timeline_arrow(snapshot: &TimelineSnapshot) -> Result<Vec<u8>> {
    let mut fields = vec![Field::new("ts_us", DataType::Int64, false)];
    fields.extend(timeline_totals_fields());
    fields.extend([
        Field::new("funding_income_quote", DataType::Float64, false),
        Field::new("total_nav_before_fee_quote", DataType::Float64, false),
        Field::new("total_nav_after_fee_quote", DataType::Float64, false),
    ]);
    fields.extend(estimated_funding_fields());
    let schema = Arc::new(Schema::new_with_metadata(
        fields,
        timeline_arrow_metadata(snapshot, "account_pnl"),
    ));
    let mut payload = Vec::new();
    {
        let mut writer = StreamWriter::try_new_with_options(
            &mut payload,
            schema.as_ref(),
            arrow_write_options()?,
        )?;
        for rows in snapshot.report.points.chunks(PNL_ARROW_BATCH_ROWS) {
            let mut columns: Vec<ArrayRef> = vec![Arc::new(Int64Array::from(
                rows.iter().map(|row| row.ts_us).collect::<Vec<_>>(),
            ))];
            columns.extend(timeline_totals_arrays(rows.iter().map(|row| &row.totals)));
            let funding: BTreeMap<_, _> = snapshot
                .funding
                .points
                .iter()
                .map(|point| (point.ts_us, point))
                .collect();
            for select in [0, 1, 2] {
                columns.push(Arc::new(Float64Array::from(
                    rows.iter()
                        .map(|row| {
                            funding.get(&row.ts_us).map_or_else(
                                || match select {
                                    0 => 0.0,
                                    1 => row.totals.nav_change_before_fee_quote,
                                    _ => row.totals.nav_change_after_fee_quote,
                                },
                                |point| match select {
                                    0 => point.funding_income_quote,
                                    1 => point.total_nav_before_fee_quote,
                                    _ => point.total_nav_after_fee_quote,
                                },
                            )
                        })
                        .collect::<Vec<_>>(),
                )));
            }
            let estimated: BTreeMap<_, _> = snapshot
                .estimated_funding
                .points
                .iter()
                .map(|p| (p.ts_us, p))
                .collect();
            columns.extend(estimated_funding_arrays(
                rows.iter().map(|row| estimated.get(&row.ts_us).copied()),
            ));
            writer.write(&RecordBatch::try_new(Arc::clone(&schema), columns)?)?;
        }
        writer.finish()?;
    }
    Ok(payload)
}

fn encode_strategy_timeline_arrow(snapshot: &TimelineSnapshot) -> Result<Vec<u8>> {
    let mut fields = vec![
        Field::new("strategy_name", DataType::Utf8, false),
        Field::new("ts_us", DataType::Int64, false),
    ];
    fields.extend(timeline_totals_fields());
    fields.extend(estimated_funding_fields());
    let mut metadata = timeline_arrow_metadata(snapshot, "strategy_pnl");
    metadata.insert(
        "strategy_count".to_string(),
        snapshot.report.strategy_points.len().to_string(),
    );
    metadata.insert("row_shape".to_string(), "long".to_string());
    let schema = Arc::new(Schema::new_with_metadata(fields, metadata));
    let rows = snapshot
        .report
        .strategy_points
        .iter()
        .flat_map(|strategy| {
            strategy
                .points
                .iter()
                .map(move |point| (strategy.strategy.as_str(), point))
        })
        .collect::<Vec<_>>();
    let estimated: BTreeMap<_, _> = snapshot
        .estimated_funding
        .strategies
        .iter()
        .flat_map(|strategy| {
            strategy
                .points
                .iter()
                .map(move |p| ((strategy.strategy.as_str(), p.ts_us), p))
        })
        .collect();
    let mut payload = Vec::new();
    {
        let mut writer = StreamWriter::try_new_with_options(
            &mut payload,
            schema.as_ref(),
            arrow_write_options()?,
        )?;
        for batch_rows in rows.chunks(PNL_ARROW_BATCH_ROWS) {
            let mut columns: Vec<ArrayRef> = vec![
                Arc::new(StringArray::from(
                    batch_rows
                        .iter()
                        .map(|(strategy, _)| *strategy)
                        .collect::<Vec<_>>(),
                )),
                Arc::new(Int64Array::from(
                    batch_rows
                        .iter()
                        .map(|(_, point)| point.ts_us)
                        .collect::<Vec<_>>(),
                )),
            ];
            columns.extend(timeline_totals_arrays(
                batch_rows.iter().map(|(_, point)| &point.totals),
            ));
            columns.extend(estimated_funding_arrays(batch_rows.iter().map(
                |(strategy, point)| estimated.get(&(*strategy, point.ts_us)).copied(),
            )));
            writer.write(&RecordBatch::try_new(Arc::clone(&schema), columns)?)?;
        }
        writer.finish()?;
    }
    Ok(payload)
}

fn encode_strategy_pnl_arrow(
    report: &nav::StrategyPnlReport,
    generated_at_us: i64,
) -> Result<Vec<u8>> {
    let metadata = HashMap::from([
        ("account".to_string(), report.account.clone()),
        ("compression".to_string(), "zstd".to_string()),
        ("dataset".to_string(), "strategy_fill_pnl".to_string()),
        ("end_ts_us".to_string(), report.end_ts_us.to_string()),
        ("generated_at_us".to_string(), generated_at_us.to_string()),
        (
            "schema_version".to_string(),
            TIMELINE_ARROW_SCHEMA_VERSION.to_string(),
        ),
        ("source_id".to_string(), report.source_id.clone()),
        ("start_ts_us".to_string(), report.start_ts_us.to_string()),
        ("strategy_name".to_string(), report.strategy_name.clone()),
        ("valuation".to_string(), report.valuation.to_string()),
    ]);
    let schema = Arc::new(Schema::new_with_metadata(
        vec![
            Field::new("source_id", DataType::Utf8, false),
            Field::new("account", DataType::Utf8, false),
            Field::new("strategy_name", DataType::Utf8, false),
            Field::new("row_kind", DataType::Utf8, false),
            Field::new("ts_us", DataType::Int64, false),
            Field::new("record_key", DataType::Utf8, true),
            Field::new("symbol", DataType::Utf8, true),
            Field::new("venue", DataType::Utf8, true),
            Field::new("fill_count", DataType::UInt64, false),
            Field::new("realized_pnl_before_fee_quote", DataType::Float64, false),
            Field::new("estimated_trading_fee_quote", DataType::Float64, false),
            Field::new("realized_pnl_after_fee_quote", DataType::Float64, false),
            Field::new("floating_pnl_quote", DataType::Float64, false),
            Field::new("nav_change_before_fee_quote", DataType::Float64, false),
            Field::new("nav_change_after_fee_quote", DataType::Float64, false),
        ],
        metadata,
    ));
    let options = IpcWriteOptions::default()
        .try_with_compression(Some(CompressionType::ZSTD))?
        .try_with_compression_level(Some(3))?;
    let mut payload = Vec::new();
    {
        let mut writer =
            StreamWriter::try_new_with_options(&mut payload, schema.as_ref(), options)?;
        for rows in report.rows.chunks(PNL_ARROW_BATCH_ROWS) {
            writer.write(&strategy_pnl_record_batch(
                Arc::clone(&schema),
                report,
                rows,
            )?)?;
        }
        writer.finish()?;
    }
    Ok(payload)
}

fn strategy_pnl_record_batch(
    schema: Arc<Schema>,
    report: &nav::StrategyPnlReport,
    rows: &[nav::StrategyPnlRow],
) -> Result<RecordBatch> {
    let columns: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from(
            rows.iter()
                .map(|row| {
                    row.execution_source_id
                        .as_deref()
                        .unwrap_or(&report.source_id)
                })
                .collect::<Vec<_>>(),
        )),
        Arc::new(StringArray::from(vec![report.account.as_str(); rows.len()])),
        Arc::new(StringArray::from(vec![
            report.strategy_name.as_str();
            rows.len()
        ])),
        Arc::new(StringArray::from(
            rows.iter()
                .map(|row| row.row_kind.as_str())
                .collect::<Vec<_>>(),
        )),
        Arc::new(Int64Array::from(
            rows.iter().map(|row| row.ts_us).collect::<Vec<_>>(),
        )),
        Arc::new(StringArray::from(
            rows.iter()
                .map(|row| row.record_key.as_deref())
                .collect::<Vec<_>>(),
        )),
        Arc::new(StringArray::from(
            rows.iter()
                .map(|row| row.symbol.as_deref())
                .collect::<Vec<_>>(),
        )),
        Arc::new(StringArray::from(
            rows.iter()
                .map(|row| row.venue.as_deref())
                .collect::<Vec<_>>(),
        )),
        Arc::new(UInt64Array::from(
            rows.iter()
                .map(|row| row.totals.fill_count)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            rows.iter()
                .map(|row| row.totals.realized_pnl_before_fee_quote)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            rows.iter()
                .map(|row| row.totals.estimated_trading_fee_quote)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            rows.iter()
                .map(|row| row.totals.realized_pnl_after_fee_quote)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            rows.iter()
                .map(|row| row.totals.floating_pnl_quote)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            rows.iter()
                .map(|row| row.totals.nav_change_before_fee_quote)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Float64Array::from(
            rows.iter()
                .map(|row| row.totals.nav_change_after_fee_quote)
                .collect::<Vec<_>>(),
        )),
    ];
    Ok(RecordBatch::try_new(schema, columns)?)
}

fn is_timeline_request_error(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    message.starts_with("start timestamp")
        || message.starts_with("end timestamp")
        || message.starts_with("none of the requested symbols")
}

fn is_strategy_pnl_request_error(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    message.starts_with("start timestamp")
        || message.starts_with("end timestamp")
        || message.starts_with("strategy_name")
        || message.starts_with("source_id")
}

fn bad_request(message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse { error: message }),
    )
        .into_response()
}

async fn refresh_loop(state: WebState) {
    let period = Duration::from_secs(state.refresh_interval_secs);
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dependents_started = false;
    loop {
        tokio::select! {
            _ = interval.tick() => {},
            _ = state.dashboard_reload.notified() => {},
        }
        match refresh_dashboard_cache(&state).await {
            Ok(()) if !dependents_started => {
                // Preserve the prior dependency on a complete first report for
                // analysis workers and financial automation, without gating POSTs.
                if state.klines.enabled() {
                    state.theoretical_targets.refresh();
                }
                recent_day::spawn(state.clone());
                spawn_funding_collectors(&state);
                equity_history::spawn(state.clone());
                cumulative_funding::spawn(state.clone());
                nav_monitor::spawn(state.clone());
                state.bnb.spawn(state.config.sources.clone());
                state.auto_earn.spawn(state.config.sources.clone());
                dependents_started = true;
            }
            Ok(()) => {}
            Err(error) => {
                warn!(error = ?error, "failed to refresh CTA dashboard; retaining last good report");
            }
        }
    }
}

async fn build_dashboard(
    config: &AppConfig,
    pool: &PgPool,
    refresh_interval_secs: u64,
    live_equity: &LiveEquityHub,
    nav_history_store: &Arc<std::sync::Mutex<nav::NavHistoryStore>>,
    previous: Option<Arc<nav::NavTimelineCache>>,
) -> Result<DashboardBuild> {
    let started = Instant::now();
    let now_ms = unix_now_ms();
    let (fee_rates, theoretical_fees) = postgres::load_analysis_fee_rates(pool).await?;
    let theoretical_fees = Arc::new(theoretical_fees);
    let nav_config = config.clone().with_fee_rates(&fee_rates);
    let mut snapshots = nav::SourcePositionSnapshots::new();
    let mut strategy_snapshots = nav::SourceStrategyPositionSnapshots::new();
    let allocation_snapshots = nav::allocation::load(pool).await?;
    for source in config.sources.iter().filter(|source| source.enabled) {
        if let Some(snapshot) = postgres::load_latest_position_snapshot(pool, &source.id).await? {
            snapshots.insert(source.id.clone(), snapshot);
        }
        if let Some(snapshot) =
            postgres::load_latest_strategy_position_snapshot(pool, &source.id).await?
        {
            strategy_snapshots.insert(source.id.clone(), snapshot);
        }
    }
    let accounts = config
        .sources
        .iter()
        .map(|source| {
            let reading = live_equity.get(&source.id);
            let live = reading.as_ref().and_then(|reading| reading.equity.clone());
            let account_pnl_start_ts_us = snapshots
                .get(&source.id)
                .map(|snapshot| snapshot.snapshot_ts_us);
            let strategy_pnl_start_ts_us = strategy_snapshots
                .get(&source.id)
                .filter(|snapshot| {
                    account_pnl_start_ts_us
                        .is_none_or(|account_start| snapshot.snapshot_ts_us >= account_start)
                })
                .map(|snapshot| snapshot.snapshot_ts_us)
                .or(account_pnl_start_ts_us);
            DashboardAccount {
                source_id: source.id.clone(),
                account: source.display_name().to_string(),
                venue: source.venue.clone(),
                enabled: source.enabled,
                execution_sources: Vec::new(),
                gateway_prefix: source.gateway_prefix.clone(),
                kind: source.kind,
                configurable: source.exec_config_url.is_some(),
                target_proxy_enabled: source.target_proxy.is_some(),
                open_position_symbol_count: None,
                access_level: None,
                strategy_twap_enabled: None,
                can_edit_alias: false,
                display_alias: None,
                account_pnl_start_ts_us,
                strategy_pnl_start_ts_us,
                recent_day: None,
                live_equity_usdt: live.as_ref().map(|snapshot| snapshot.equity_usdt),
                live_equity_status: live
                    .as_ref()
                    .map(|snapshot| live_equity_status(snapshot.ts_ms, now_ms)),
                unified_account: reading
                    .as_ref()
                    .is_some_and(|reading| reading.unified_account),
                uni_mmr: reading.as_ref().and_then(|reading| reading.uni_mmr),
                uni_mmr_status: reading
                    .as_ref()
                    .and_then(|reading| reading.uni_mmr_ts_ms)
                    .map(|ts_ms| live_equity_status(ts_ms, now_ms)),
                funding: Default::default(),
                cumulative_funding: None,
                total_nav_before_fee_quote: None,
                total_nav_after_fee_quote: None,
            }
        })
        .collect();

    let nav_history_store = Arc::clone(nav_history_store);
    let (report, histories, snapshots, strategy_snapshots, nav_timelines) =
        tokio::task::spawn_blocking(move || {
            let snapshots = Arc::new(snapshots);
            let strategy_snapshots = Arc::new(strategy_snapshots);
            let mut store = nav_history_store.lock().unwrap_or_else(|p| p.into_inner());
            let nav_timelines = if let Some(daily) = store.daily.clone() {
                Arc::new(nav::NavTimelineCache::refresh_daily(
                    nav_config,
                    snapshots.clone(),
                    strategy_snapshots.clone(),
                    &allocation_snapshots,
                    &mut store,
                    previous.as_deref(),
                    daily,
                    unix_now_us(),
                )?)
            } else {
                let mut histories = store.refresh(&nav_config)?;
                nav::allocation::attach(&mut histories, &allocation_snapshots);
                Arc::new(nav::NavTimelineCache::refresh(
                    nav_config,
                    snapshots.clone(),
                    strategy_snapshots.clone(),
                    Arc::new(histories),
                    previous.as_deref(),
                )?)
            };
            let histories = nav_timelines.histories();
            let report = nav_timelines.dashboard_report();
            anyhow::Ok((
                report,
                histories,
                snapshots,
                strategy_snapshots,
                nav_timelines,
            ))
        })
        .await
        .context("CTA dashboard rebuild task failed")??;
    if let Err(error) = postgres::refresh_source_symbol_index(pool, &histories).await {
        warn!(error = %error, "failed to refresh source symbol index");
    }
    let duration_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);

    Ok(DashboardBuild {
        scan_started_ms: now_ms,
        dashboard: DashboardSnapshot {
            generated_at_us: unix_now_us(),
            generation_duration_ms: duration_ms,
            refresh_interval_secs,
            accounts,
            report,
        },
        nav_histories: histories,
        position_snapshots: snapshots,
        strategy_position_snapshots: strategy_snapshots,
        nav_timelines,
        theoretical_fees,
        fee_rates: Arc::new(fee_rates),
    })
}

fn unix_now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
        .try_into()
        .unwrap_or(i64::MAX)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            warn!(?error, "failed to install Ctrl-C handler");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                warn!(?error, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn cold_analysis_reports_loading_and_retries_without_empty_nav() {
        let (_dir, state, id, start, end) = timeline_test_state(7);
        state.pool.close().await;
        let first = state.cache.write().await.loaded.take().unwrap();
        let visible = BTreeSet::from([id.clone()]);
        let response = dashboard(
            State(state.clone()),
            Query(DashboardQuery::default()),
            Extension(VisibleSources(visible.clone())),
            Extension(ConfigurableSources(BTreeSet::new())),
        )
        .await
        .err()
        .unwrap()
        .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "2");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["loading"], true);
        assert!(value.get("report").is_none());
        let response = account_timeline(
            State(state.clone()),
            Query(TimelineQuery {
                start_ms: Some(start / 1000),
                end_ms: Some(end / 1000),
                source_ids: Some(id),
                include_theoretical: Some(false),
                ..Default::default()
            }),
            Extension(VisibleSources(visible.clone())),
            HeaderMap::new(),
        )
        .await
        .err()
        .unwrap()
        .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let response = health(State(state.clone()), Extension(VisibleSources(visible)))
            .await
            .into_response();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["status"], "loading");
        assert_eq!(value["generated_at_us"], 0);
        // The closed SQL pool makes the real refresh fail before any disk replay.
        assert!(refresh_dashboard_cache(&state).await.is_err());
        let mut cache = state.cache.write().await;
        assert!(cache.last_attempt_at_us > 0);
        assert!(
            !cache
                .report()
                .unwrap_err()
                .downcast_ref::<AnalysisUnavailable>()
                .unwrap()
                .loading
        );
        assert!(cache.previous().is_none());
        cache.complete(Ok(first)).unwrap();
        let generation = cache.report().unwrap().dashboard.generated_at_us;
        let previous = cache.previous().unwrap();
        drop(cache);
        assert!(refresh_dashboard_cache(&state).await.is_err());
        let mut cache = state.cache.write().await;
        assert_eq!(
            cache.report().unwrap().dashboard.generated_at_us,
            generation
        );
        assert!(Arc::ptr_eq(&cache.previous().unwrap(), &previous));
        let retry = cache.loaded.take().unwrap();
        cache.complete(Ok(retry)).unwrap();
        assert!(cache.last_refresh_error.is_none());
    }

    #[tokio::test]
    async fn compact_dashboard_preserves_totals_and_counts_parent_and_execution_leg_positions() {
        let (_dir, state, id, _, _) = timeline_test_state(7);
        let mut report = state
            .cache
            .read()
            .await
            .report()
            .unwrap()
            .dashboard
            .report
            .clone();
        let mut leg = report.sources[0].clone();
        leg.source_id = "execution-leg".into();
        for symbol in &mut leg.symbols {
            symbol.long_position_value_quote = 0.0;
            symbol.short_position_value_quote = 0.0;
        }
        report.sources[0].execution_sources.push(leg);
        let mut expected = report.clone();
        let before_bytes = serde_json::to_vec(&report).unwrap().len();
        let counts = compact_dashboard_report(&mut report);
        assert_eq!(counts[&id], 1);
        assert_eq!(counts["execution-leg"], 0);
        expected.aggregate.symbols.clear();
        expected.sources[0].symbols.clear();
        expected.sources[0].execution_sources[0].symbols.clear();
        assert_eq!(report, expected);
        assert!(serde_json::to_vec(&report).unwrap().len() < before_bytes);
    }

    use std::io::Cursor;

    use arrow_array::Array;
    use arrow_ipc::reader::StreamReader;

    use super::*;

    #[test]
    fn unix_timestamp_is_positive_microseconds() {
        assert!(unix_now_us() > 1_000_000_000_000_000);
    }

    #[test]
    fn experimental_algorithm_token_is_exact_and_only_required_on_gated_changes() {
        let mut headers = HeaderMap::new();
        assert!(require_experimental_algorithm_token(&headers, false).is_ok());
        assert!(require_experimental_algorithm_token(&headers, true).is_err());

        headers.insert(
            EXPERIMENTAL_ALGORITHM_TOKEN_HEADER,
            HeaderValue::from_static("wrong"),
        );
        assert!(require_experimental_algorithm_token(&headers, true).is_err());
        headers.insert(
            EXPERIMENTAL_ALGORITHM_TOKEN_HEADER,
            HeaderValue::from_static(EXPERIMENTAL_ALGORITHM_TOKEN),
        );
        assert!(require_experimental_algorithm_token(&headers, true).is_ok());
    }

    #[test]
    fn only_new_experimental_symbol_overrides_require_the_token() {
        let request = SavePositionStrategyRequest {
            strategy_name: "cta_alpha".to_string(),
            targets: BTreeMap::from([(
                "BTCUSDT".to_string(),
                crate::order_config::TargetPosition::new(1.0, 0).unwrap(),
            )]),
            symbol_order_strategy_overrides: BTreeMap::from([(
                "BTCUSDT".to_string(),
                "pov_order".to_string(),
            )]),
            paced_twap_minutes: None,
        };
        let mut pov_parameters = crate::order_config::OrderParameters::default();
        pov_parameters.algorithm = crate::order_config::ExecutionAlgorithm::Pov;
        let orders = vec![strategy_catalog::OrderStrategy {
            strategy_name: "pov_order".to_string(),
            order_parameters: pov_parameters,
            updated_at_us: 1,
        }];

        assert!(changed_override_uses_experimental_algorithm(
            &request, None, &orders
        ));
        let previous = strategy_catalog::PositionStrategy {
            strategy_name: request.strategy_name.clone(),
            targets: request.targets.clone(),
            symbol_order_strategy_overrides: request.symbol_order_strategy_overrides.clone(),
            paced_twap_minutes: None,
            updated_at_us: 1,
        };
        assert!(!changed_override_uses_experimental_algorithm(
            &request,
            Some(&previous),
            &orders
        ));
    }

    #[test]
    fn experimental_binding_gate_covers_select_and_reenable_only() {
        assert!(experimental_binding_change_requires_token(
            Some(ExecutionAlgorithm::Pov),
            "pov_order",
            None,
            None,
            1.0,
        ));
        assert!(experimental_binding_change_requires_token(
            Some(ExecutionAlgorithm::Chase),
            "chase_order",
            Some("batch_order"),
            Some(1.0),
            1.0,
        ));
        assert!(experimental_binding_change_requires_token(
            Some(ExecutionAlgorithm::Pov),
            "pov_order",
            Some("pov_order"),
            Some(0.0),
            1.0,
        ));
        assert!(!experimental_binding_change_requires_token(
            Some(ExecutionAlgorithm::Pov),
            "pov_order",
            Some("pov_order"),
            Some(1.0),
            0.0,
        ));
        assert!(!experimental_binding_change_requires_token(
            Some(ExecutionAlgorithm::Batch),
            "batch_order",
            Some("pov_order"),
            Some(1.0),
            1.0,
        ));
    }

    #[test]
    fn trading_account_mode_gate_allows_zero_targets_only() {
        let targets = BTreeMap::from([
            (
                "BTCUSDT".to_string(),
                crate::order_config::TargetPosition::new(0.0, 0).unwrap(),
            ),
            (
                "ETHUSDT".to_string(),
                crate::order_config::TargetPosition::new(-0.0, -1).unwrap(),
            ),
        ]);
        assert!(!targets_require_trading_account_mode(&targets));

        let targets = BTreeMap::from([(
            "BTCUSDT".to_string(),
            crate::order_config::TargetPosition::new(0.001, 0).unwrap(),
        )]);
        assert!(targets_require_trading_account_mode(&targets));
    }

    #[test]
    fn parses_csv_query_values_without_losing_source_identity() {
        assert_eq!(
            parse_csv(Some("trade01, trade02"), false),
            vec!["trade01", "trade02"]
        );
        assert_eq!(
            parse_csv(Some("btcusdt, ETHUSDT"), true),
            vec!["BTCUSDT", "ETHUSDT"]
        );
    }

    #[test]
    fn validates_millisecond_timestamp_conversion() {
        assert_eq!(milliseconds_to_microseconds(123, "startMs"), Ok(123_000));
        assert!(milliseconds_to_microseconds(-1, "startMs").is_err());
        assert!(milliseconds_to_microseconds(i64::MAX, "endMs").is_err());
    }

    #[tokio::test]
    async fn long_window_timeline_handlers_succeed_without_funding_or_minute_prices() {
        assert_long_window_timeline_handlers(90).await;
    }

    #[tokio::test]
    async fn timeline_handlers_clamp_windows_longer_than_local_history() {
        assert_long_window_timeline_handlers(45).await;
    }

    #[tokio::test]
    async fn account_pnl_arrow_uses_the_same_opening_positions_as_the_nav_page() {
        use crate::snapshot::{
            PositionSnapshot, SnapshotPosition, StrategyPositionSnapshot, StrategySnapshotPosition,
        };

        for (account_qty, strategy_qty, account_is_newer, expected_nav) in [
            (None, Some(3.0), false, 90.0),
            (None, Some(-3.0), false, -30.0),
            (Some(3.0), None, false, 90.0),
            (Some(1.0), Some(3.0), false, 90.0),
            (Some(3.0), Some(1.0), true, 90.0),
            (None, None, false, 30.0),
        ] {
            let (_dir, state, id, start, end) = timeline_test_state(90);
            let snapshots = Arc::new(
                account_qty
                    .map(|quantity| {
                        (
                            id.clone(),
                            PositionSnapshot {
                                source_id: id.clone(),
                                snapshot_ts_us: start - if account_is_newer { 1 } else { 2 },
                                positions: vec![SnapshotPosition {
                                    symbol: "BTCUSDT".into(),
                                    venue_code: 1,
                                    quantity,
                                    reference_price: Some(100.0),
                                }],
                            },
                        )
                    })
                    .into_iter()
                    .collect(),
            );
            let strategy_snapshots = Arc::new(
                strategy_qty
                    .map(|quantity| {
                        (
                            id.clone(),
                            StrategyPositionSnapshot {
                                opening_restatement: None,
                                source_id: id.clone(),
                                snapshot_ts_us: start - if account_is_newer { 2 } else { 1 },
                                positions: vec![StrategySnapshotPosition {
                                    strategy_name: "alpha".into(),
                                    symbol: "BTCUSDT".into(),
                                    venue_code: 1,
                                    quantity,
                                    reference_price: 100.0,
                                }],
                            },
                        )
                    })
                    .into_iter()
                    .collect(),
            );
            {
                let mut cache = state.cache.write().await;
                let cache = cache.loaded.as_mut().unwrap();
                cache.nav_timelines = Arc::new(
                    nav::NavTimelineCache::build(
                        state.config.as_ref().clone(),
                        snapshots,
                        strategy_snapshots,
                        cache.nav_histories.clone(),
                    )
                    .unwrap(),
                );
            }
            let query = || TimelineQuery {
                start_ms: Some(start / 1000),
                end_ms: Some(end / 1000),
                source_ids: Some(id.clone()),
                include_theoretical: Some(false),
                ..Default::default()
            };
            let visible = BTreeSet::from([id.clone()]);
            let page = timeline(
                State(state.clone()),
                Query(query()),
                Extension(VisibleSources(visible.clone())),
                HeaderMap::new(),
            )
            .await
            .unwrap_or_else(|error| panic!("NAV page request failed: {}", error.0));
            let page: serde_json::Value = serde_json::from_slice(
                &axum::body::to_bytes(page.into_body(), usize::MAX)
                    .await
                    .unwrap(),
            )
            .unwrap();
            let expected = page["report"]["points"].as_array().unwrap();
            assert_eq!(
                page["report"]["summary"]["nav_change_before_fee_quote"],
                expected_nav,
            );

            let response = account_pnl_arrow(
                State(state),
                Query(query()),
                Extension(VisibleSources(visible)),
            )
            .await
            .unwrap_or_else(|error| panic!("account PnL request failed: {}", error.0));
            assert_eq!(response.status(), StatusCode::OK);
            let payload = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let reader = StreamReader::try_new_buffered(Cursor::new(payload), None).unwrap();
            assert_eq!(reader.schema().metadata()["dataset"], "account_pnl");
            assert!(reader.schema().field_with_name("strategy_name").is_err());
            let mut offset = 0;
            for batch in reader {
                let batch = batch.unwrap();
                for row in 0..batch.num_rows() {
                    let point = &expected[offset + row];
                    let ts = batch["ts_us"]
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .unwrap();
                    assert_eq!(ts.value(row), point["ts_us"].as_i64().unwrap());
                    for name in [
                        "realized_pnl_before_fee_quote",
                        "floating_pnl_quote",
                        "estimated_trading_fee_quote",
                        "nav_change_before_fee_quote",
                        "nav_change_after_fee_quote",
                    ] {
                        let values = batch[name].as_any().downcast_ref::<Float64Array>().unwrap();
                        assert!(
                            (values.value(row) - point[name].as_f64().unwrap()).abs() < 1e-10,
                            "{name} differs with account={account_qty:?}, strategy={strategy_qty:?}",
                        );
                    }
                }
                offset += batch.num_rows();
            }
            assert_eq!(offset, expected.len());
        }
    }

    pub(super) fn timeline_test_state(
        history_days: i64,
    ) -> (tempfile::TempDir, WebState, String, i64, i64) {
        let dir = tempfile::tempdir().unwrap();
        let day = crate::funding_rates::DAY_US;
        let end = (unix_now_us() / 1000 - 60_000) * 1000;
        let start = end - history_days * day;
        let mut config: AppConfig =
            toml::from_str(include_str!("../config/cta-manager.example.toml")).unwrap();
        config.sources.truncate(1);
        config.sources[0].id = "timeline-fixture".into();
        config.sources[0].enabled = true;
        config.sources[0].venue = "binance-futures".into();
        config.sources[0].rocksdb_path = dir.path().join("exec");
        config.kline.rocksdb_path = dir.path().join("manager");
        config.kline.enabled = false;
        config.funding_rates.enabled = false;
        let id = config.sources[0].id.clone();
        let events = [
            (start, 1, 100.0, 2.0),
            (end - 40 * day, 2, 110.0, 1.0),
            (end - day, 2, 120.0, 0.5),
        ]
        .into_iter()
        .map(|(ts, side, price, qty)| {
            Arc::<nav::NavEvent>::new(
                nav::NavEventFields {
                    record_key: ts.to_string().into(),
                    event_ts_us: ts,
                    create_ts_us: ts,
                    update_ts_us: ts,
                    signal_ts_us: ts,
                    symbol: "BTCUSDT".into(),
                    client_order_id: ts,
                    venue_code: 1,
                    venue: "BinanceFutures".into(),
                    order_type_code: 1,
                    side_code: side,
                    price,
                    amount_update: qty,
                    from_key_text: "batch_exec:alpha".into(),
                    fill_liquidity: None,
                    report_liquidity: None,
                }
                .into(),
            )
        })
        .collect();
        let histories = Arc::new(BTreeMap::from([(
            id.clone(),
            nav::NavSourceHistory::from_test_events(events),
        )]));
        let nav_timelines = Arc::new(
            nav::NavTimelineCache::build(
                config.clone(),
                Arc::default(),
                Arc::default(),
                histories.clone(),
            )
            .unwrap(),
        );
        let cache = Arc::new(RwLock::new(CacheState {
            loaded: Some(DashboardBuild {
                scan_started_ms: end / 1_000,
                dashboard: DashboardSnapshot {
                    generated_at_us: end,
                    generation_duration_ms: 0,
                    refresh_interval_secs: 60,
                    accounts: Vec::new(),
                    report: nav_timelines.dashboard_report(),
                },
                nav_histories: histories,
                position_snapshots: Arc::default(),
                strategy_position_snapshots: Arc::default(),
                nav_timelines,
                theoretical_fees: Arc::default(),
                fee_rates: Arc::default(),
            }),
            last_attempt_at_us: end,
            last_refresh_error: None,
        }));
        let db = ManagerDb::open(&config.kline.rocksdb_path).unwrap();
        let position_archive = Arc::new(PositionArchive::open(db.clone()).unwrap());
        let config = Arc::new(config);
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        let egress = crate::bfusd_auto::TreasuryEgress::new(config.treasury.clone());
        let redis_runtime = RedisRuntime::connect(Default::default()).unwrap();
        let reload_notify = ReloadNotifyHub::spawn();
        // Clients stay idle: these handlers must use only the prepared local NAV
        // generation when all optional REST data is unavailable.
        let state = WebState {
            cache,
            strategy_twap: Arc::new(strategy_twap::Settings::open(db.clone(), &config).unwrap()),
            recent_day: Arc::default(),
            dashboard_refresh: gate.clone(),
            dashboard_reload: Arc::default(),
            configuration_lock: Arc::default(),
            publication_locks: Default::default(),
            targets: Arc::default(),
            factual_jobs: Arc::new(tokio::sync::Semaphore::new(4)),
            account_modes: Arc::default(),
            configuration_notify: Arc::default(),
            nav_history_store: Arc::default(),
            pool: sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgresql://localhost/unused_timeline_test")
                .unwrap(),
            exec_config: ExecConfigClient::new(1).unwrap(),
            live_equity: LiveEquityHub::default(),
            account_overview: crate::account_overview::AccountOverview::open(db.clone()).unwrap(),
            external_overviews: vec![],
            overview_export: Default::default(),
            nav_monitor: Arc::new(crate::account_overview::nav::Store::open(db.clone()).unwrap()),
            theoretical_targets: crate::theoretical_nav::TheoreticalTargetCache::new(
                config.clone(),
                position_archive.clone(),
            ),
            klines: Arc::new(KlineStore::from_db(db.clone(), config.kline.clone()).unwrap()),
            position_archive,
            viz_snapshot: VizSnapshotClient::new(1).unwrap(),
            refresh_interval_secs: 60,
            auto_earn: AutoEarnHub::new(&config, gate.clone(), egress.clone()).unwrap(),
            bnb: crate::bnb_auto::BnbManager::new(
                &config,
                gate,
                egress,
                redis_runtime.clone(),
                reload_notify.clone(),
            )
            .unwrap(),
            funding_daily: Arc::new(
                crate::funding_daily::FundingDailyStore::open(db.clone()).unwrap(),
            ),
            cumulative_funding: Arc::default(),
            funding: crate::funding::FundingHub::new(&config),
            funding_rates: crate::funding_rates::FundingRateCache::new(
                config.funding_rates.clone(),
            )
            .unwrap(),
            config,
            redis_runtime,
            reload_notify,
        };
        (dir, state, id, start, end)
    }

    fn enable_fixture_klines(dir: &tempfile::TempDir, state: &mut WebState) {
        let trading = dir.path().join("test-egress.toml");
        std::fs::write(&trading, "local_ips=['198.51.100.4']").unwrap();
        let db = ManagerDb::open(&dir.path().join("marks")).unwrap();
        state.klines = Arc::new(
            KlineStore::from_db(
                db,
                crate::config::KlineConfig {
                    enabled: true,
                    local_ip: Some("198.51.100.50".parse().unwrap()),
                    public_ip: Some("198.51.100.50".parse().unwrap()),
                    trade_engine_configs: vec![trading],
                    ..state.config.kline.clone()
                },
            )
            .unwrap(),
        );
    }

    #[tokio::test]
    async fn recent_day_is_precomputed_for_each_mode_and_served_only_to_authorized_queries() {
        use crate::kline::{DAY_US, MINUTE_US};
        use prost::Message;
        let (dir, mut state, id, _, end) = timeline_test_state(7);
        enable_fixture_klines(&dir, &mut state);
        let end = (end - MINUTE_US).div_euclid(MINUTE_US) * MINUTE_US;
        let start = end - DAY_US;
        let bars = (start - MINUTE_US..end)
            .step_by(MINUTE_US as usize)
            .map(|open_ts_us| crate::kline::Kline {
                open_ts_us,
                open: 120.0,
                high: 120.0,
                low: 120.0,
                close: 120.0,
                base_volume: 1.0,
                quote_volume: 120.0,
                trades: 1,
            })
            .collect::<Vec<_>>();
        state
            .klines
            .save_page("BTCUSDT", start - MINUTE_US, end, &bars)
            .unwrap();

        let query = |recent_day| TimelineQuery {
            start_ms: Some(start / 1_000),
            end_ms: Some(end / 1_000),
            source_ids: Some(id.clone()),
            include_theoretical: Some(true),
            max_points: Some(3_500),
            recent_day,
            ..Default::default()
        };
        let visible = BTreeSet::from([id.clone()]);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static(timeline_proto::CONTENT_TYPE),
        );
        let pending = browser_timeline_response(
            state.clone(),
            query(true),
            false,
            visible.clone(),
            headers.clone(),
        )
        .await
        .unwrap_or_else(IntoResponse::into_response);
        assert_eq!(pending.status(), StatusCode::SERVICE_UNAVAILABLE);

        let read_portfolio = |wire: timeline_proto::wire::Timeline| {
            let portfolio = wire
                .curves
                .into_iter()
                .find(|curve| curve.kind == timeline_proto::CurveKind::Portfolio as i32)
                .unwrap();
            (
                wire.axes[portfolio.axis as usize].clone(),
                portfolio.columns,
            )
        };
        let mut expected = BTreeMap::new();
        for allocation in [true, false] {
            let direct = rebuild_timeline_snapshot_projected(
                state.clone(),
                query(false),
                allocation,
                visible.clone(),
                true,
            )
            .await
            .unwrap_or_else(|error| panic!("{}", error.0))
            .unwrap();
            let bytes = timeline_proto::encode(&direct, timeline_proto::View::Portfolio).unwrap();
            expected.insert(
                allocation,
                read_portfolio(timeline_proto::wire::Timeline::decode(bytes.as_slice()).unwrap()),
            );
        }

        state.recent_day.dashboard_updated();
        recent_day::spawn_with_pacing(
            state.clone(),
            Duration::from_millis(5),
            Duration::from_millis(25),
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                // A requested account view can now warm before the
                // strategy view. Wait for both before dropping the dashboard.
                let windows = state.recent_day.windows(&state, &id, &visible).await;
                if windows.account_end_ms.is_some() && windows.strategy_end_ms.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the dashboard update should warm the cache in both modes");
        state.cache.write().await.loaded = None;
        for allocation in [true, false] {
            let response = browser_timeline_response(
                state.clone(),
                query(true),
                allocation,
                visible.clone(),
                headers.clone(),
            )
            .await
            .unwrap_or_else(|error| panic!("{}", error.0));
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                read_portfolio(timeline_proto::wire::Timeline::decode(body).unwrap()),
                expected[&allocation]
            );

            let denied = browser_timeline_response(
                state.clone(),
                query(true),
                allocation,
                BTreeSet::new(),
                headers.clone(),
            )
            .await
            .unwrap_or_else(|error| panic!("{}", error.0));
            assert_eq!(denied.status(), StatusCode::FORBIDDEN);
            let custom = browser_timeline_response(
                state.clone(),
                query(false),
                allocation,
                visible.clone(),
                headers.clone(),
            )
            .await
            .unwrap_or_else(IntoResponse::into_response);
            assert_eq!(custom.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    #[tokio::test]
    async fn browser_week_and_month_sample_fewer_points_with_exact_endpoints() {
        use crate::kline::{DAY_US, MINUTE_US};
        let (dir, mut state, id, _, end) = timeline_test_state(45);
        enable_fixture_klines(&dir, &mut state);
        let end = end.div_euclid(MINUTE_US) * MINUTE_US;
        let month_start = end - 30 * DAY_US + 10 * MINUTE_US;
        let bars = ((month_start - MINUTE_US)..end)
            .step_by(MINUTE_US as usize)
            .enumerate()
            .map(|(i, open_ts_us)| {
                let price = 120.0 + (i % 201) as f64;
                crate::kline::Kline {
                    open_ts_us,
                    open: price,
                    high: price,
                    low: price,
                    close: price,
                    base_volume: 1.0,
                    quote_volume: price,
                    trades: 1,
                }
            })
            .collect::<Vec<_>>();
        state
            .klines
            .save_page("BTCUSDT", month_start - MINUTE_US, end, &bars)
            .unwrap();
        for (start, minutes) in [(end - 7 * DAY_US, 30), (month_start, 60)] {
            let query = || TimelineQuery {
                start_ms: Some(start / 1000),
                end_ms: Some(end / 1000),
                source_ids: Some(id.clone()),
                include_theoretical: Some(false),
                max_points: Some(3500),
                ..Default::default()
            };
            let report = |protobuf| {
                rebuild_timeline_snapshot_projected(
                    state.clone(),
                    query(),
                    true,
                    BTreeSet::from([id.clone()]),
                    protobuf,
                )
            };
            let original = report(false)
                .await
                .unwrap_or_else(|e| panic!("{}", e.0))
                .unwrap()
                .report;
            let browser = report(true)
                .await
                .unwrap_or_else(|e| panic!("{}", e.0))
                .unwrap()
                .report;
            assert_eq!(browser.valuation, nav::minute_marks::VALUATION);
            assert!(original.points.len() > browser.points.len());
            assert_eq!(browser.summary, original.summary);
            assert_eq!(browser.cta_summary, original.cta_summary);
            assert_eq!(browser.points.first(), original.points.first());
            assert_eq!(browser.points.last(), original.points.last());
            for point in &browser.points[1..browser.points.len() - 1] {
                assert_eq!(point.ts_us % (minutes * MINUTE_US), 0);
                let i = original
                    .points
                    .binary_search_by_key(&point.ts_us, |p| p.ts_us)
                    .unwrap();
                assert_eq!(point, &original.points[i]);
            }
        }
        assert_eq!(state.klines.status().requests, 0);
    }

    #[tokio::test]
    async fn paired_timeline_values_slippage_at_the_theoretical_cutoff() {
        let (dir, mut state, id, _, end) = timeline_test_state(90);
        let minute = crate::kline::MINUTE_US;
        let end = end.div_euclid(minute) * minute;
        let start = end - 60 * minute;
        enable_fixture_klines(&dir, &mut state);
        let bars = (start - minute..end)
            .step_by(minute as usize)
            .enumerate()
            .map(|(index, open_ts_us)| {
                let price = 120.0 + index as f64;
                crate::kline::Kline {
                    open_ts_us,
                    open: price,
                    high: price,
                    low: price,
                    close: price,
                    base_volume: 0.0,
                    quote_volume: 0.0,
                    trades: 0,
                }
            })
            .collect::<Vec<_>>();
        state
            .klines
            .save_page("BTCUSDT", start - minute, end, &bars)
            .unwrap();
        state.theoretical_targets.refresh();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let status = state.theoretical_targets.status();
                assert!(status.last_error.is_none(), "{:?}", status.last_error);
                if status.ready && !status.loading {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("test target history must finish warming");
        let snapshot = rebuild_timeline_snapshot_projected(
            state.clone(),
            TimelineQuery {
                start_ms: Some(start / 1000),
                end_ms: Some(end / 1000),
                source_ids: Some(id.clone()),
                include_theoretical: Some(true),
                ..Default::default()
            },
            true,
            BTreeSet::from([id.clone()]),
            true,
        )
        .await
        .unwrap_or_else(|e| panic!("paired timeline: {}", e.0))
        .unwrap();
        let cutoff = snapshot.theoretical[0].points.last().unwrap().ts_us;
        assert!(cutoff < end);
        assert_eq!(snapshot.report.end_ts_us, end);
        assert_eq!(snapshot.execution_slippage[0].end_ts_us, Some(cutoff));
        let aligned = snapshot.report.aligned_cta_summaries[&cutoff];
        assert_ne!(aligned, snapshot.report.cta_summary);
        assert_eq!(
            snapshot.execution_slippage[0].before_fee_gap_quote,
            Some(-aligned.nav_change_before_fee_quote)
        );
        assert_eq!(state.klines.status().requests, 0);
    }

    async fn assert_long_window_timeline_handlers(history_days: i64) {
        let (_dir, state, id, start, end) = timeline_test_state(history_days);
        let day = crate::funding_rates::DAY_US;
        for days in [Some(60), Some(90), None] {
            for account in [false, true] {
                for include_theoretical in [false, true] {
                    let query = Query(TimelineQuery {
                        start_ms: days.map(|days| (end - days * day) / 1000),
                        end_ms: Some(end / 1000),
                        source_ids: Some(id.clone()),
                        include_theoretical: Some(include_theoretical),
                        ..Default::default()
                    });
                    let visible = Extension(VisibleSources(BTreeSet::from([id.clone()])));
                    let response = if account {
                        account_timeline(State(state.clone()), query, visible, HeaderMap::new())
                            .await
                    } else {
                        timeline(State(state.clone()), query, visible, HeaderMap::new()).await
                    }
                    .unwrap_or_else(|error| panic!("timeline handler failed: {}", error.0));
                    assert_eq!(response.status(), StatusCode::OK);
                    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    let report = &value["report"];
                    assert_eq!(
                        report["start_ts_us"],
                        days.map_or(start, |days| (end - days * day).max(start))
                    );
                    assert_eq!(report["earliest_start_ts_us"], start);
                    assert_eq!(report["end_ts_us"], end);
                    assert_eq!(report["valuation"], "quantity_fifo_window_delta");
                    assert_eq!(
                        report["summary"]["fill_count"],
                        if days == Some(60) && history_days > 60 {
                            2
                        } else {
                            3
                        }
                    );
                    assert_eq!(report["summary"]["realized_pnl_before_fee_quote"], 20.0);
                    assert!(value["estimated_funding"]["income_quote"].is_null());
                    assert!(value["estimated_funding"]["unavailable_reason"].is_string());
                    assert!(
                        value["execution_slippage"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .all(|s| s["unavailable_reason"].is_string())
                    );
                }
            }
        }
        assert_eq!(state.klines.status().requests, 0);
    }

    fn timeline_snapshot_for_arrow() -> TimelineSnapshot {
        let mut totals = nav::NavTotals::default();
        totals.fill_count = 3;
        totals.realized_pnl_before_fee_quote = 11.25;
        totals.floating_pnl_quote = -2.5;
        totals.estimated_trading_fee_quote = 0.75;
        totals.nav_change_before_fee_quote = 8.75;
        totals.nav_change_after_fee_quote = 8.0;
        let points = vec![
            nav::NavTimelinePoint {
                ts_us: 1_000,
                gross_position_value_quote: 0.0,
                net_position_value_quote: 0.0,
                totals: nav::NavTotals::default(),
            },
            nav::NavTimelinePoint {
                ts_us: 2_000,
                gross_position_value_quote: 100.0,
                net_position_value_quote: 100.0,
                totals,
            },
        ];
        TimelineSnapshot {
            generated_at_us: 3_000,
            generation_duration_ms: 1,
            report: nav::NavTimelineReport {
                valuation: "quantity_fifo_window_delta",
                earliest_start_ts_us: 1_000,
                start_ts_us: 1_000,
                end_ts_us: 2_000,
                selected_source_ids: vec!["trade01".to_string()],
                available_symbols: vec!["BTCUSDT".to_string()],
                selected_symbols: vec!["BTCUSDT".to_string()],
                available_strategies: vec!["cta_alpha".to_string()],
                summary: totals,
                symbols: Vec::new(),
                points: points.clone(),
                symbol_points: Vec::new(),
                strategy_points: vec![nav::StrategyNavTimeline {
                    strategy: "cta_alpha".to_string(),
                    symbol_count: 1,
                    gross_position_value_quote: 100.0,
                    net_position_value_quote: 100.0,
                    summary: totals,
                    points,
                }],
                sampled: false,
                cta_summary: Default::default(),
                aligned_cta_summaries: BTreeMap::new(),
                aligned_strategy_summaries: BTreeMap::new(),
            },
            theoretical: Vec::new(),
            execution_slippage: Default::default(),
            funding: Default::default(),
            estimated_funding: Default::default(),
        }
    }

    #[test]
    fn estimated_funding_arrow_is_nullable_and_matches_json_strategy_totals() {
        use arrow_array::Array;
        let mut snapshot = timeline_snapshot_for_arrow();
        let payload = encode_strategy_timeline_arrow(&snapshot).unwrap();
        let mut reader = StreamReader::try_new_buffered(Cursor::new(payload), None).unwrap();
        let rows = reader.next().unwrap().unwrap();
        assert_eq!(
            rows.column_by_name("estimated_funding_income_quote")
                .unwrap()
                .null_count(),
            2
        );
        let point = crate::funding::FundingNavPoint {
            ts_us: 2_000,
            funding_income_quote: -0.2,
            total_nav_before_fee_quote: 8.55,
            total_nav_after_fee_quote: 7.8,
        };
        snapshot.estimated_funding.income_quote = Some(-0.2);
        snapshot.estimated_funding.points = vec![point.clone()];
        snapshot.estimated_funding.strategies =
            vec![crate::funding_rates::StrategyFundingEstimate {
                strategy: "cta_alpha".into(),
                income_quote: -0.2,
                income_by_asset: BTreeMap::from([("USDC".into(), -0.2)]),
                total_nav_before_fee_quote: 8.55,
                total_nav_after_fee_quote: 7.8,
                points: vec![point],
            }];
        for payload in [
            encode_strategy_timeline_arrow(&snapshot).unwrap(),
            encode_account_timeline_arrow(&snapshot).unwrap(),
        ] {
            let mut reader = StreamReader::try_new_buffered(Cursor::new(payload), None).unwrap();
            let rows = reader.next().unwrap().unwrap();
            let income = rows
                .column_by_name("estimated_funding_income_quote")
                .unwrap()
                .as_any()
                .downcast_ref::<Float64Array>()
                .unwrap();
            assert!(income.is_null(0));
            assert_eq!(income.value(1), -0.2);
            let total = rows
                .column_by_name("estimated_total_nav_after_fee_quote")
                .unwrap()
                .as_any()
                .downcast_ref::<Float64Array>()
                .unwrap();
            assert_eq!(total.value(1), 7.8);
        }
    }

    #[test]
    fn account_timeline_arrow_is_a_versioned_table_with_separate_pnl_columns() {
        let payload = encode_account_timeline_arrow(&timeline_snapshot_for_arrow()).unwrap();
        let mut reader = StreamReader::try_new_buffered(Cursor::new(payload), None).unwrap();
        assert_eq!(
            reader.schema().metadata().get("dataset"),
            Some(&"account_pnl".to_string())
        );
        assert_eq!(
            reader.schema().metadata().get("schema_version"),
            Some(&TIMELINE_ARROW_SCHEMA_VERSION.to_string())
        );
        let batch = reader.next().unwrap().unwrap();
        assert_eq!(batch.num_rows(), 2);
        let realized = batch
            .column_by_name("realized_pnl_before_fee_quote")
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        let floating = batch
            .column_by_name("floating_pnl_quote")
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert_eq!(realized.value(1).to_bits(), 11.25_f64.to_bits());
        assert_eq!(floating.value(1).to_bits(), (-2.5_f64).to_bits());
    }

    #[test]
    fn strategy_timeline_arrow_is_a_long_table() {
        let payload = encode_strategy_timeline_arrow(&timeline_snapshot_for_arrow()).unwrap();
        let mut reader = StreamReader::try_new_buffered(Cursor::new(payload), None).unwrap();
        assert_eq!(
            reader.schema().metadata().get("dataset"),
            Some(&"strategy_pnl".to_string())
        );
        assert_eq!(
            reader.schema().metadata().get("row_shape"),
            Some(&"long".to_string())
        );
        let batch = reader.next().unwrap().unwrap();
        assert_eq!(batch.num_rows(), 2);
        let strategies = batch
            .column_by_name("strategy_name")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(strategies.value(0), "cta_alpha");
        assert_eq!(strategies.value(1), "cta_alpha");
    }

    #[test]
    fn strategy_pnl_arrow_stream_round_trips_without_losing_float_values() {
        let mut totals = nav::NavTotals::default();
        totals.nav_change_after_fee_quote = 12.345_678_901;
        let report = nav::StrategyPnlReport {
            valuation: "quantity_fifo_window_delta",
            source_id: "trade01".to_string(),
            account: "account-01".to_string(),
            strategy_name: "cta_alpha".to_string(),
            start_ts_us: 1_000,
            end_ts_us: 2_000,
            rows: vec![
                nav::StrategyPnlRow {
                    execution_source_id: None,
                    row_kind: nav::StrategyPnlRowKind::WindowStart,
                    ts_us: 1_000,
                    record_key: None,
                    symbol: None,
                    venue: None,
                    totals: nav::NavTotals::default(),
                },
                nav::StrategyPnlRow {
                    execution_source_id: None,
                    row_kind: nav::StrategyPnlRowKind::WindowEnd,
                    ts_us: 2_000,
                    record_key: None,
                    symbol: None,
                    venue: None,
                    totals,
                },
            ],
        };

        let payload = encode_strategy_pnl_arrow(&report, 3_000).unwrap();
        let mut reader = StreamReader::try_new_buffered(Cursor::new(payload), None).unwrap();
        assert_eq!(
            reader.schema().metadata().get("compression"),
            Some(&"zstd".to_string())
        );
        assert_eq!(
            reader.schema().metadata().get("strategy_name"),
            Some(&"cta_alpha".to_string())
        );
        let batch = reader.next().unwrap().unwrap();
        assert_eq!(batch.num_rows(), 2);
        let kinds = batch
            .column_by_name("row_kind")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(kinds.value(0), "window_start");
        assert_eq!(kinds.value(1), "window_end");
        let after_fee = batch
            .column_by_name("nav_change_after_fee_quote")
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert_eq!(after_fee.value(1).to_bits(), 12.345_678_901_f64.to_bits());
        assert!(reader.next().is_none());
    }

    #[test]
    fn strategy_pnl_summary_uses_the_terminal_window_totals() {
        let mut terminal = nav::NavTotals::default();
        terminal.fill_count = 3;
        terminal.nav_change_after_fee_quote = 12.5;
        let report = nav::StrategyPnlReport {
            valuation: "quantity_fifo_window_delta",
            source_id: "trade01".to_string(),
            account: "account-01".to_string(),
            strategy_name: "cta_alpha".to_string(),
            start_ts_us: 1_000,
            end_ts_us: 2_000,
            rows: vec![
                nav::StrategyPnlRow {
                    execution_source_id: None,
                    row_kind: nav::StrategyPnlRowKind::WindowStart,
                    ts_us: 1_000,
                    record_key: None,
                    symbol: None,
                    venue: None,
                    totals: nav::NavTotals::default(),
                },
                nav::StrategyPnlRow {
                    execution_source_id: None,
                    row_kind: nav::StrategyPnlRowKind::WindowEnd,
                    ts_us: 2_000,
                    record_key: None,
                    symbol: None,
                    venue: None,
                    totals: terminal,
                },
            ],
        };

        let summary = strategy_pnl_summary_from_report(report, 3_000, 4);
        assert_eq!(summary.generated_at_us, 3_000);
        assert_eq!(summary.generation_duration_ms, 4);
        assert_eq!(summary.totals, terminal);
    }

    #[test]
    fn resolve_publish_source_requires_enabled_exec_config() {
        let mut config = crate::config::AppConfig {
            mode: Default::default(),
            accounts: Default::default(),
            database: crate::config::DatabaseConfig {
                url_env: "CRYPTO_CTA_LOCAL_DATABASE_URL".into(),
                max_connections: 1,
            },
            dashboard: crate::config::DashboardConfig::default(),
            order_config: crate::config::OrderConfigSettings::default(),
            redis: crate::config::RedisSettings::default(),
            kline: crate::config::KlineConfig::default(),
            monitor: crate::config::MonitorConfig::default(),
            treasury: crate::config::TreasuryConfig::default(),
            funding: Default::default(),
            funding_rates: Default::default(),
            archive: Default::default(),
            sources: vec![crate::config::SourceConfig {
                id: "binance_exec_trade01".into(),
                account: "trade01".into(),
                alias: None,
                venue: "binance-futures".into(),
                kind: Default::default(),
                rocksdb_path: std::path::PathBuf::from("/tmp/missing"),
                enabled: true,
                monitor_enabled: true,
                estimated_fee_rate: None,
                maker_fee_rate: None,
                taker_fee_rate: None,
                quote_fee_rates: Default::default(),
                gateway_prefix: Some("/exec_trade01".into()),
                exec_config_url: Some("http://127.0.0.1:18161/".into()),
                exec_viz_url: None,
                ipc_namespace: None,
                account_ipc_service: None,
                legacy_share_unit_usdt: None,
                env_path: None,
                target_proxy: None,
            }],
        };
        assert!(resolve_publish_source(&config, "binance_exec_trade01").is_ok());
        config.sources[0].enabled = false;
        let disabled = resolve_publish_source(&config, "binance_exec_trade01").unwrap_err();
        assert_eq!(disabled.status, StatusCode::BAD_REQUEST);
        config.sources[0].enabled = true;
        config.sources[0].exec_config_url = None;
        let missing = resolve_publish_source(&config, "binance_exec_trade01").unwrap_err();
        assert_eq!(missing.status, StatusCode::NOT_FOUND);
        let unknown = resolve_publish_source(&config, "missing").unwrap_err();
        assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn manager_publish_client_download_is_the_checked_in_script() {
        let script = std::str::from_utf8(MANAGER_PUBLISH_CLIENT).unwrap();
        assert!(script.contains("put-position"));
        assert!(script.contains("automatically republishes every active"));
        assert!(script.contains("Manager writes Redis on a reconnecting long connection"));
        assert!(script.contains(r#"{"strategy_name":"CTA_A","targets":{"BTCUSDT":-0.006}}"#));
        assert!(script.contains("catalog/accounts/"));
        assert!(script.contains("/bindings/"));
        assert!(script.contains("/publish"));
        assert!(script.contains(r#""el01": "http://172.16.30.42:10041/manager/api/""#));
        assert!(script.contains(r#""jp-meta": "http://13.115.227.29:4191/manager/api/""#));
        assert!(script.contains("--target"));
        assert!(!script.contains("/exec_trade01/config/api/strategy"));
        assert_eq!(
            MANAGER_PUBLISH_CLIENT,
            include_bytes!("../scripts/manager_publish_client.py")
        );
    }

    #[test]
    fn symbols_merge_index_rows_with_snapshot_anchors() {
        let source = crate::config::SourceConfig {
            id: "binance_exec_trade01".into(),
            account: "trade01".into(),
            alias: None,
            venue: "binance-futures".into(),
            kind: Default::default(),
            rocksdb_path: std::path::PathBuf::from("/tmp/missing"),
            enabled: true,
            monitor_enabled: true,
            estimated_fee_rate: None,
            maker_fee_rate: None,
            taker_fee_rate: None,
            quote_fee_rates: Default::default(),
            gateway_prefix: None,
            exec_config_url: None,
            exec_viz_url: None,
            ipc_namespace: None,
            account_ipc_service: None,
            legacy_share_unit_usdt: None,
            env_path: None,
            target_proxy: None,
        };
        let config = crate::config::AppConfig {
            mode: Default::default(),
            accounts: Default::default(),
            database: crate::config::DatabaseConfig {
                url_env: "CRYPTO_CTA_LOCAL_DATABASE_URL".into(),
                max_connections: 1,
            },
            dashboard: crate::config::DashboardConfig::default(),
            order_config: crate::config::OrderConfigSettings::default(),
            redis: crate::config::RedisSettings::default(),
            kline: crate::config::KlineConfig::default(),
            monitor: crate::config::MonitorConfig::default(),
            treasury: crate::config::TreasuryConfig::default(),
            funding: Default::default(),
            funding_rates: Default::default(),
            archive: Default::default(),
            sources: vec![source],
        };
        let sources = resolve_sources(&config, &[]).unwrap();
        let rows = vec![postgres::SourceSymbol {
            source_id: "binance_exec_trade01".into(),
            symbol: "BTCUSDT".into(),
            venue_code: 1,
            venue: "binance-futures".into(),
            first_event_ts_us: Some(10),
            first_fill_ts_us: Some(12),
            last_fill_ts_us: Some(20),
        }];
        let mut snapshots = nav::SourcePositionSnapshots::new();
        snapshots.insert(
            "binance_exec_trade01".to_string(),
            crate::snapshot::PositionSnapshot {
                source_id: "binance_exec_trade01".into(),
                snapshot_ts_us: 1,
                positions: vec![crate::snapshot::SnapshotPosition {
                    symbol: "ETHUSDT".into(),
                    venue_code: 1,
                    quantity: 1.0,
                    reference_price: None,
                }],
            },
        );

        let views = merge_symbol_rows(
            &sources,
            rows,
            &snapshots,
            &nav::SourceStrategyPositionSnapshots::new(),
        );

        assert_eq!(views.len(), 1);
        let symbols = &views[0].symbols;
        assert_eq!(symbols.len(), 2);
        assert_eq!(symbols[0].symbol, "BTCUSDT");
        assert_eq!(symbols[0].venue.as_deref(), Some("binance-futures"));
        assert_eq!(symbols[0].first_fill_ts_us, Some(12));
        assert_eq!(symbols[1].symbol, "ETHUSDT");
        assert_eq!(symbols[1].venue, None);
        assert_eq!(symbols[1].first_fill_ts_us, None);
    }

    #[test]
    fn creating_position_strategies_requires_a_session_even_with_a_publish_token() {
        let shaokai = AuthUser {
            user_id: 3,
            username: "shaokai".into(),
            role: "user".into(),
        };
        let dzy = AuthUser {
            user_id: 7,
            username: "dzy".into(),
            role: "user".into(),
        };
        let admin = AuthUser {
            role: "admin".into(),
            ..shaokai.clone()
        };
        for token_matches in [false, true] {
            assert!(!position_publish_allowed(None, None, token_matches));
            for user in [&shaokai, &dzy, &admin] {
                assert!(position_publish_allowed(Some(user), None, token_matches));
            }
        }
    }

    #[test]
    fn existing_position_strategies_keep_owner_grants_and_token_authorization() {
        let access = crate::strategy_catalog::PositionAccess {
            created_by_user_id: Some(3),
            publish_token_hash: Some(auth::publish_token_hash("owner-token")),
            open_visibility: false,
            manager_user_ids: vec![7],
            grants: BTreeMap::from([(11, "view".into()), (12, "configure".into())]),
        };
        for (user_id, role, allowed) in [
            (3, "user", true),
            (7, "user", true),
            (11, "user", false),
            (12, "user", true),
            (99, "user", false),
            (99, "admin", true),
        ] {
            let user = AuthUser {
                user_id,
                username: format!("user-{user_id}"),
                role: role.into(),
            };
            assert_eq!(
                position_publish_allowed(Some(&user), Some(&access), false),
                allowed
            );
            assert!(position_publish_allowed(Some(&user), Some(&access), true));
        }
        assert!(!position_publish_allowed(None, Some(&access), false));
        assert!(position_publish_allowed(None, Some(&access), true));
        let tokenless = crate::strategy_catalog::PositionAccess {
            publish_token_hash: None,
            ..access.clone()
        };
        assert!(position_publish_allowed(None, Some(&tokenless), false));
        let unrelated = AuthUser {
            user_id: 99,
            username: "unrelated".into(),
            role: "user".into(),
        };
        assert!(!position_publish_allowed(
            Some(&unrelated),
            Some(&tokenless),
            false
        ));
        // Making a strategy visible does not grant its viewers publish access.
        let visible = crate::strategy_catalog::PositionAccess {
            open_visibility: true,
            ..access
        };
        assert!(!position_publish_allowed(
            Some(&unrelated),
            Some(&visible),
            false
        ));
    }

    #[test]
    fn strategy_publish_tokens_are_managed_only_by_the_creator_or_an_admin() {
        let mut access = crate::strategy_catalog::PositionAccess {
            created_by_user_id: Some(3),
            publish_token_hash: None,
            open_visibility: false,
            manager_user_ids: vec![7],
            grants: BTreeMap::from([
                (3, "view".into()),
                (11, "view".into()),
                (12, "configure".into()),
            ]),
        };
        for open_visibility in [false, true] {
            access.open_visibility = open_visibility;
            for has_creator in [false, true] {
                access.created_by_user_id = has_creator.then_some(3);
                for (user_id, role, allowed) in [
                    (3, "user", has_creator),
                    (7, "user", false),
                    (11, "user", false),
                    (12, "user", false),
                    (99, "user", false),
                    (99, "admin", true),
                ] {
                    let user = AuthUser {
                        user_id,
                        username: format!("user-{user_id}"),
                        role: role.into(),
                    };
                    assert_eq!(position_publish_token_allowed(&user, &access), allowed);
                }
            }
        }
    }

    #[test]
    fn strategy_token_routes_reach_the_ownership_check_and_other_admin_routes_stay_protected() {
        let access = auth::SourceAccess {
            view: BTreeSet::new(),
            configure: BTreeSet::new(),
        };
        for path in [
            "/api/catalog/position-strategies/rbf_mid/publish-token",
            "/api/catalog/position-strategies/rbf_mid/publish-token/reset",
        ] {
            assert_eq!(
                request_permission_error(false, false, None, path, &access),
                None,
            );
        }
        for path in [
            "/api/catalog/position-strategies/rbf_mid/managers",
            "/api/catalog/publish-tokens",
            "/api/catalog/publish-tokens/1",
        ] {
            assert_eq!(
                request_permission_error(false, false, None, path, &access),
                Some("administrator permission required"),
            );
            assert_eq!(
                request_permission_error(true, false, None, path, &access),
                None,
            );
        }
    }

    #[test]
    fn position_access_token_rules() {
        let open = crate::strategy_catalog::PositionAccess {
            created_by_user_id: None,
            publish_token_hash: None,
            open_visibility: true,
            manager_user_ids: vec![],
            grants: BTreeMap::new(),
        };
        assert!(!open.token_required());
        assert!(!open.user_can_publish(7));
        assert!(open.user_can_view(99));

        let private = crate::strategy_catalog::PositionAccess {
            created_by_user_id: Some(3),
            open_visibility: false,
            ..open.clone()
        };
        assert!(private.user_can_view(3));
        assert!(!private.user_can_view(99));

        let protected = crate::strategy_catalog::PositionAccess {
            created_by_user_id: Some(3),
            publish_token_hash: Some(auth::publish_token_hash("s3cret-token")),
            open_visibility: false,
            manager_user_ids: vec![7],
            grants: BTreeMap::from([(11, "view".to_string()), (12, "configure".to_string())]),
        };
        assert!(protected.token_required());
        assert!(protected.user_can_publish(3));
        assert!(protected.user_can_publish(7));
        assert!(!protected.user_can_publish(8));
        assert!(protected.user_can_view(3));
        assert!(protected.user_can_view(7));
        assert!(protected.user_can_view(11));
        assert!(!protected.user_can_view(8));
        // Creators, managers and configure grantees can bind the strategy
        // and manage its grants; view grants alone do not allow configuration.
        assert!(protected.user_can_configure(3));
        assert!(protected.user_can_manage_grants(3));
        assert!(protected.user_can_configure(7));
        assert!(protected.user_can_configure(12));
        assert!(protected.user_can_manage_grants(12));
        assert!(!protected.user_can_configure(11));
        assert!(!protected.user_can_configure(8));
        assert!(auth::publish_token_matches(
            Some("s3cret-token"),
            protected.publish_token_hash.as_deref().unwrap()
        ));
        assert!(!auth::publish_token_matches(
            Some("wrong-token"),
            protected.publish_token_hash.as_deref().unwrap()
        ));
        assert!(!auth::publish_token_matches(
            None,
            protected.publish_token_hash.as_deref().unwrap()
        ));
    }

    #[test]
    fn visible_accounts_allow_alias_edits_but_not_other_configuration() {
        let access = auth::SourceAccess {
            view: BTreeSet::from([
                "alias-only".into(),
                "view-only".into(),
                "configure-only".into(),
            ]),
            configure: BTreeSet::from(["configure-only".into()]),
        };
        for (source, expected) in [
            ("alias-only", None),
            ("view-only", None),
            ("configure-only", None),
            (
                "hidden",
                Some("you are not authorized to view or configure this account"),
            ),
        ] {
            let path = format!("/api/catalog/accounts/{source}/alias");
            assert_eq!(
                request_permission_error(false, false, source_id_from_path(&path), &path, &access),
                expected
            );
            assert_eq!(
                request_permission_error(true, false, source_id_from_path(&path), &path, &access),
                if source == "hidden" { expected } else { None }
            );
        }
        for suffix in [
            "fee-rates",
            "bindings",
            "grants",
            "funding",
            "exec-order-rate-limits",
        ] {
            let path = format!("/api/catalog/accounts/alias-only/{suffix}");
            for is_admin in [false, true] {
                assert_eq!(
                    request_permission_error(
                        is_admin,
                        false,
                        source_id_from_path(&path),
                        &path,
                        &access
                    ),
                    Some("you are not authorized to configure this account")
                );
            }
        }
    }

    #[test]
    fn treasury_operations_require_the_selected_accounts_configure_permission() {
        let access = auth::SourceAccess {
            view: BTreeSet::from(["account-a".into(), "account-b".into()]),
            configure: BTreeSet::from(["account-a".into()]),
        };
        for suffix in [
            "bfusd-auto",
            "bfusd-auto/run",
            "bfusd-auto/resume",
            "bnb-auto",
            "bnb-auto/run",
            "bnb-auto/preview",
            "bnb-auto/acknowledge",
        ] {
            for (source, expected) in [
                ("account-a", None),
                (
                    "account-b",
                    Some("you are not authorized to configure this account"),
                ),
                (
                    "account-c",
                    Some("you are not authorized to view or configure this account"),
                ),
            ] {
                let path = format!("/api/catalog/accounts/{source}/{suffix}");
                let source_id = source_id_from_path(&path);
                assert_eq!(source_id, Some(source));
                for is_admin in [false, true] {
                    assert_eq!(
                        request_permission_error(is_admin, false, source_id, &path, &access),
                        expected,
                        "{path}"
                    );
                }
            }
        }
        for suffix in ["bfusd-auto", "bnb-auto"] {
            let path = format!("/api/catalog/accounts/account-b/{suffix}");
            assert_eq!(
                request_permission_error(false, true, source_id_from_path(&path), &path, &access),
                None
            );
        }
    }

    #[test]
    fn shares_history_requires_view_permission_for_its_account() {
        let access = auth::SourceAccess {
            view: BTreeSet::from(["account-a".into()]),
            configure: BTreeSet::new(),
        };
        for is_admin in [false, true] {
            for (source, expected) in [
                ("account-a", None),
                (
                    "account-b",
                    Some("you are not authorized to view or configure this account"),
                ),
            ] {
                let path = format!("/api/catalog/accounts/{source}/shares-history");
                assert_eq!(
                    request_permission_error(
                        is_admin,
                        true,
                        source_id_from_path(&path),
                        &path,
                        &access
                    ),
                    expected,
                );
            }
        }
    }

    #[test]
    fn source_grants_allow_only_their_account_mutations() {
        let access = auth::SourceAccess {
            view: BTreeSet::from([
                "binance_exec_trade01".to_string(),
                "binance_exec_trade02".to_string(),
            ]),
            configure: BTreeSet::from(["binance_exec_trade01".to_string()]),
        };
        let grants_path = "/api/catalog/position-strategies/sk/grants";
        let account_path = "/api/catalog/accounts/binance_exec_trade01/bindings";
        for path in [
            "/api/catalog/virtual-accounts",
            "/api/catalog/virtual-accounts/model",
        ] {
            assert_eq!(
                request_permission_error(false, false, None, path, &access),
                None
            );
            assert_eq!(
                request_permission_error(true, false, None, path, &access),
                None
            );
        }
        assert_eq!(
            request_permission_error(
                false,
                false,
                source_id_from_path("/api/catalog/accounts/binance_exec_trade01/configuration"),
                "/api/catalog/accounts/binance_exec_trade01/configuration",
                &access
            ),
            None
        );
        assert_eq!(
            request_permission_error(
                false,
                false,
                source_id_from_path("/api/catalog/accounts/binance_exec_trade02/configuration"),
                "/api/catalog/accounts/binance_exec_trade02/configuration",
                &access
            ),
            Some("you are not authorized to configure this account")
        );
        // Reads need the view tier; writes need the configure tier.
        assert_eq!(
            request_permission_error(false, true, None, "/api/timeline", &access),
            None
        );
        assert_eq!(
            request_permission_error(
                false,
                true,
                Some("binance_exec_trade02"),
                account_path,
                &access
            ),
            None
        );
        assert_eq!(
            request_permission_error(
                false,
                false,
                Some("binance_exec_trade01"),
                account_path,
                &access
            ),
            None
        );
        assert_eq!(
            request_permission_error(
                false,
                false,
                Some("binance_exec_trade02"),
                account_path,
                &access
            ),
            Some("you are not authorized to configure this account")
        );
        assert_eq!(
            request_permission_error(
                false,
                true,
                Some("binance_exec_trade03"),
                "/api/order-config/binance_exec_trade03/strategies",
                &access
            ),
            Some("you are not authorized to view or configure this account")
        );
        // Delegated grant edits pass through to their own strategy-level check.
        assert_eq!(
            request_permission_error(false, false, None, grants_path, &access),
            None
        );
        assert_eq!(
            request_permission_error(false, false, None, "/api/catalog/order-strategies", &access),
            None
        );
        assert_eq!(
            request_permission_error(
                false,
                false,
                None,
                "/api/catalog/order-strategies/default_order",
                &access
            ),
            None
        );
        assert_eq!(
            request_permission_error(
                false,
                false,
                None,
                "/api/catalog/order-strategies/default_order/grants",
                &access
            ),
            Some("administrator permission required")
        );
        assert_eq!(
            request_permission_error(false, false, None, "/api/auth/users", &access),
            Some("administrator permission required")
        );
        assert_eq!(
            request_permission_error(
                true,
                false,
                Some("binance_exec_trade03"),
                account_path,
                &access
            ),
            Some("you are not authorized to view or configure this account")
        );
    }

    #[test]
    fn exec_order_rate_limit_validation_accepts_disabled_and_rejects_out_of_range() {
        assert_eq!(validate_exec_order_rate_limit("limit", 0).unwrap(), 0);
        assert_eq!(validate_exec_order_rate_limit("limit", 400).unwrap(), 400);
        assert!(validate_exec_order_rate_limit("limit", -1).is_err());
        assert!(validate_exec_order_rate_limit("limit", i64::from(i32::MAX) + 1).is_err());
    }
}

async fn list_virtual_accounts(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Extension(visible): Extension<VisibleSources>,
) -> Result<Response, ApiError> {
    let _guard = state.configuration_lock.read().await;
    let mut accounts = virtual_accounts::list(&state.pool).await?;
    for account in &mut accounts {
        account.permissions_for(&user);
    }
    if !user.is_admin() {
        let visibility = strategy_catalog::list_position_visibility(&state.pool).await?;
        accounts.retain(|account| account.user_can_view(&user, &visibility));
    }
    let orders = strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username);
    accounts.retain(|account| orders.allows_virtual(account));
    let visible_virtuals: BTreeSet<_> = accounts.iter().map(|a| a.virtual_id.clone()).collect();
    for account in &mut accounts {
        account.parents.retain(|id| visible_virtuals.contains(id));
        account
            .followers
            .retain(|follower| visible.0.contains(&follower.source_id));
    }
    Ok((NO_STORE, Json(accounts)).into_response())
}

async fn validate_virtual_activation(
    state: &WebState,
    source_id: &str,
    bindings: &[virtual_accounts::VirtualBinding],
    multiplier: f64,
) -> Result<(), String> {
    let source = resolve_publish_source(&state.config, source_id).map_err(|e| e.message)?;
    let current_positions = current_position_strategies(&state)
        .await
        .map_err(|e| e.to_string())?;
    virtual_accounts::validate_source_bindings(&state.pool, source, bindings, &current_positions)
        .await
        .map_err(|e| e.to_string())?;
    let effective =
        virtual_accounts::effective_bindings(bindings, multiplier).map_err(|e| e.to_string())?;
    let positions = current_position_strategies(&state)
        .await
        .map_err(|e| e.to_string())?;
    for b in effective {
        if let Some(position) = positions
            .iter()
            .find(|p| p.strategy_name == b.position_strategy_name)
        {
            let projection = state
                .redis_runtime
                .project_targets(source, &position.targets, b.shares)
                .map_err(|e| e.to_string())?;
            let targets = projection.map_or_else(
                || strategy_catalog::scale_targets(&position.targets, b.shares),
                |p| p.targets,
            );
            strategy_catalog::validate_targets(&targets)?;
            state
                .redis_runtime
                .validate_cta_targets(source_id, &targets)
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

async fn create_virtual_account(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Extension(visible): Extension<VisibleSources>,
    Json(request): Json<SaveVirtualAccount>,
) -> Result<Response, ApiError> {
    save_virtual_account_response(&state, &user, &visible, None, request).await
}

async fn save_virtual_account(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Extension(visible): Extension<VisibleSources>,
    Path(virtual_id): Path<String>,
    Json(request): Json<SaveVirtualAccount>,
) -> Result<Response, ApiError> {
    save_virtual_account_response(&state, &user, &visible, Some(&virtual_id), request).await
}

async fn save_virtual_account_response(
    state: &WebState,
    user: &AuthUser,
    visible: &VisibleSources,
    virtual_id: Option<&str>,
    request: SaveVirtualAccount,
) -> Result<Response, ApiError> {
    let _guard = state.targets.edit(&state.configuration_lock).await;
    if let Some(id) = virtual_id {
        let Some(account) = virtual_account_for_user(state, user, id).await? else {
            return Ok(not_found("virtual account was not found"));
        };
        if !account.can_configure {
            return Ok(forbidden(
                "Virtual creator or delegated manager permission required",
            ));
        }
    }
    let visibility = strategy_catalog::list_position_visibility(&state.pool).await?;
    if !user.is_admin() {
        let mut candidates = virtual_accounts::list(&state.pool).await?;
        for account in &mut candidates {
            account.permissions_for(user);
        }
        if request.children.iter().flatten().any(|child| {
            !candidates.iter().any(|account| {
                account.virtual_id == child.virtual_id && account.user_can_view(user, &visibility)
            })
        }) {
            return Ok(forbidden(
                "Virtual view permission required for every child account",
            ));
        }
    }
    // Resolve before permission/venue checks, including all descendants and zero edges.
    let expanded = match virtual_accounts::preview_virtual(&state.pool, virtual_id, &request).await
    {
        Ok(bindings) => bindings,
        Err(error) => return Ok(catalog_error(error)),
    };
    let access = strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username);
    if expanded
        .iter()
        .any(|binding| !access.allows(&binding.order_strategy_name))
    {
        return Ok(forbidden("order template is outside your allowed catalog"));
    }
    let positions = current_position_strategies(&state).await?;
    let orders = strategy_catalog::list_order_strategies(&state.pool).await?;
    if !user.is_admin()
        && expanded.iter().any(|binding| {
            !visibility.iter().any(|v| {
                v.strategy_name == binding.position_strategy_name && v.user_can_view(user.user_id)
            })
        })
    {
        return Ok(forbidden(
            "position strategy view permission required for all nested Virtual bindings",
        ));
    }
    for b in &expanded {
        if !positions
            .iter()
            .any(|p| p.strategy_name == b.position_strategy_name)
            || !orders
                .iter()
                .any(|o| o.strategy_name == b.order_strategy_name)
        {
            return Ok(bad_request(format!(
                "unknown strategy in binding {}",
                b.binding_name
            )));
        }
    }
    let followers = match virtual_id {
        Some(id) => virtual_accounts::followers(&state.pool, id).await?,
        None => vec![],
    };
    for source_id in followers {
        let AccountConfiguration::Follow { follows } =
            virtual_accounts::configuration(&state.pool, &source_id).await?
        else {
            continue;
        };
        let combined = match virtual_accounts::preview_bindings(
            &state.pool,
            &follows,
            virtual_id.map(|id| (id, &request)),
        )
        .await
        {
            Ok(bindings) => bindings,
            Err(error) => return Ok(catalog_error(error)),
        };
        if let Err(message) = validate_virtual_activation(state, &source_id, &combined, 1.0).await {
            if !visible.0.contains(&source_id) {
                return Ok(bad_request(
                    "a following account rejected the configuration".to_string(),
                ));
            }
            return Ok(bad_request(format!("source {source_id}: {message}")));
        }
    }
    let saved_id = match virtual_id {
        Some(id) => virtual_accounts::save(&state.pool, id, &request, unix_now_us(), Some(user))
            .await
            .map(|()| id.to_string()),
        None => {
            virtual_accounts::create(&state.pool, &request, Some(user.user_id), unix_now_us()).await
        }
    };
    match saved_id {
        Ok(id) => {
            state.configuration_notify.notify_one();
            let mut saved = virtual_account_for_user(state, user, &id).await?;
            if let Some(account) = &mut saved {
                account
                    .followers
                    .retain(|follower| visible.0.contains(&follower.source_id));
            }
            Ok((NO_STORE, Json(saved)).into_response())
        }
        Err(error) => Ok(catalog_error(error)),
    }
}

async fn delete_virtual_account(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(virtual_id): Path<String>,
) -> Result<Response, ApiError> {
    let _guard = state.targets.edit(&state.configuration_lock).await;
    let Some(account) = virtual_account_for_user(&state, &user, &virtual_id).await? else {
        return Ok(not_found("virtual account was not found"));
    };
    if !account.can_configure {
        return Ok(forbidden(
            "Virtual creator or delegated manager permission required",
        ));
    }
    match virtual_accounts::delete(&state.pool, &virtual_id).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT.into_response()),
        Ok(false) => Ok(not_found("virtual account was not found")),
        Err(error) => Ok(catalog_error(error)),
    }
}

async fn virtual_account_for_user(
    state: &WebState,
    user: &AuthUser,
    id: &str,
) -> Result<Option<virtual_accounts::VirtualAccount>, ApiError> {
    let mut accounts = virtual_accounts::list(&state.pool).await?;
    for account in &mut accounts {
        account.permissions_for(user);
    }
    let orders = strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username);
    accounts.retain(|account| orders.allows_virtual(account));
    let visibility = strategy_catalog::list_position_visibility(&state.pool).await?;
    let visible_ids: BTreeSet<_> = accounts
        .iter()
        .filter(|account| account.user_can_view(user, &visibility))
        .map(|account| account.virtual_id.clone())
        .collect();
    let mut account = accounts.into_iter().find(|a| a.virtual_id == id);
    if let Some(account) = &mut account {
        account.parents.retain(|id| visible_ids.contains(id));
    }
    Ok(account)
}

async fn list_virtual_grantees(State(state): State<WebState>) -> Result<Response, ApiError> {
    Ok((
        NO_STORE,
        Json(virtual_accounts::grantees(&state.pool).await?),
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveVirtualGrants {
    user_ids: Vec<i64>,
}

async fn save_virtual_grants(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(virtual_id): Path<String>,
    Json(request): Json<SaveVirtualGrants>,
) -> Result<Response, ApiError> {
    let Some(account) = virtual_account_for_user(&state, &user, &virtual_id).await? else {
        return Ok(not_found("virtual account was not found"));
    };
    if !account.can_manage_grants {
        return Ok(forbidden(
            "only the Virtual creator or administrator can manage grants",
        ));
    }
    match virtual_accounts::set_managers(&state.pool, &virtual_id, &request.user_ids).await {
        Ok(()) => Ok((
            NO_STORE,
            Json(
                virtual_account_for_user(&state, &user, &virtual_id)
                    .await?
                    .map(|a| a.managers),
            ),
        )
            .into_response()),
        Err(error) => Ok(catalog_error(error)),
    }
}

async fn save_account_configuration(
    State(state): State<WebState>,
    Extension(user): Extension<AuthUser>,
    Path(source_id): Path<String>,
    Json(request): Json<AccountConfiguration>,
) -> Result<Response, ApiError> {
    let access = strategy_catalog::OrderTemplateAccess::for_user(&state.config, &user.username);
    let _guard = state.targets.edit(&state.configuration_lock).await;
    if let Err(response) = resolve_order_config_source(&state.config, &source_id) {
        return Ok(response);
    }
    if let AccountConfiguration::Follow { follows } = &request {
        let combined = match virtual_accounts::preview_bindings(&state.pool, follows, None).await {
            Ok(bindings) => bindings,
            Err(error) => return Ok(catalog_error(error)),
        };
        for binding in &combined {
            if !access.allows(&binding.order_strategy_name) {
                return Ok(forbidden("order template is outside your allowed catalog"));
            }
            if !user.is_admin()
                && !user_can_configure_position_strategy(
                    &state.pool,
                    &user,
                    &binding.position_strategy_name,
                )
                .await?
            {
                return Ok(forbidden(
                    "strategy configure permission required to follow these virtual accounts",
                ));
            }
        }
        if let Err(message) = validate_virtual_activation(&state, &source_id, &combined, 1.0).await
        {
            return Ok(bad_request(message));
        }
    }
    match virtual_accounts::set_configuration(
        &state.pool,
        &source_id,
        &request,
        unix_now_us(),
        Some(&user),
    )
    .await
    {
        Ok(()) => {
            state.configuration_notify.notify_one();
            Ok((
                NO_STORE,
                Json(access.account_studio(
                    strategy_catalog::load_account_studio(&state.pool, &source_id).await?,
                )),
            )
                .into_response())
        }
        Err(error) => Ok(catalog_error(error)),
    }
}

fn spawn_configuration_publisher(state: WebState) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = interval.tick() => {},
                _ = state.configuration_notify.notified() => {},
            }
            let pending: Result<bool, sqlx::Error> =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM cta_follow_publish_queue)")
                    .fetch_one(&state.pool)
                    .await;
            match pending {
                Ok(false) => continue,
                Err(error) => {
                    warn!(error = %error, "failed to check pending configuration publications");
                    continue;
                }
                Ok(true) => {}
            }
            let _guard = state.targets.edit(&state.configuration_lock).await;
            if let Err(error) = publish_pending_configurations(&state).await {
                warn!(error = %error, "virtual account synchronization failed; pending changes retained");
            }
        }
    });
}

async fn publish_pending_configurations(state: &WebState) -> Result<()> {
    let has_pending: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM cta_follow_publish_queue)")
            .fetch_one(&state.pool)
            .await?;
    if !has_pending {
        return Ok(());
    }
    // Publication reads the catalog through the pool. A separate lock connection
    // keeps this safe even when the configured pool has only one connection.
    let mut connection = sqlx::PgConnection::connect_with(&state.pool.connect_options()).await?;
    let mut tx = connection.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(740913211)")
        .execute(&mut *tx)
        .await?;
    let rows = sqlx::query("SELECT source_id, binding_name, revision, archived FROM cta_follow_publish_queue ORDER BY source_id, binding_name")
        .fetch_all(&mut *tx).await?;
    for row in rows {
        let source: String = row.try_get("source_id")?;
        let binding: String = row.try_get("binding_name")?;
        let revision: i64 = row.try_get("revision")?;
        let mut archived: bool = row.try_get("archived")?;
        let result = async {
            let has_proxy = state
                .config
                .sources
                .iter()
                .any(|s| s.id == source && s.target_proxy.is_some());
            // A proxy retry may observe a new tradable-symbol snapshot. Archive
            // each such attempt and publish exactly that frozen projection.
            let projection = if !archived || has_proxy {
                let projection = archive_configuration_binding(state, &source, &binding).await?;
                archived = true;
                projection
            } else {
                None
            };
            publish_binding_with_projection(state, &source, &binding, projection.as_ref())
                .await
                .map_err(|e| anyhow::anyhow!(e.message))?;
            Ok::<(), anyhow::Error>(())
        }
        .await;
        match result {
            Ok(()) => {
                sqlx::query("DELETE FROM cta_follow_publish_queue WHERE source_id = $1 AND binding_name = $2 AND revision = $3")
                    .bind(&source).bind(&binding).bind(revision).execute(&mut *tx).await?;
            }
            Err(error) => {
                warn!(source_id = %source, binding_name = %binding, error = %error, "follow publish pending; retry scheduled");
                sqlx::query("UPDATE cta_follow_publish_queue SET archived = $4, error = $5 WHERE source_id = $1 AND binding_name = $2 AND revision = $3")
                    .bind(&source).bind(&binding).bind(revision).bind(archived).bind(error.to_string()).execute(&mut *tx).await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}

async fn archive_configuration_binding(
    state: &WebState,
    source: &str,
    binding: &str,
) -> Result<Option<crate::target_proxy::TargetProjection>> {
    // Both positive changes and stops need a frozen account-specific archive event.
    let (position, _, _, shares) = load_current_binding_parts(&state, source, binding)
        .await?
        .context("pending binding disappeared")?;
    let mut account = crate::position_archive::published_account(source, binding, shares);
    let source_config =
        resolve_publish_source(&state.config, source).map_err(|e| anyhow::anyhow!(e.message))?;
    account.target_projection =
        state
            .redis_runtime
            .project_targets(source_config, &position.targets, shares)?;
    let projection = account.target_projection.clone();
    account
        .set_theoretical_fees(postgres::load_theoretical_twap_fee_rate(&state.pool, source).await?);
    let factual = load_factual_position(state, source, binding)
        .await
        .into_iter()
        .collect();
    let archive = state.position_archive.clone();
    let received_at_us = unix_now_us();
    tokio::task::spawn_blocking(move || {
        archive.append(received_at_us, &position, factual, vec![account])
    })
    .await??;
    Ok(projection)
}

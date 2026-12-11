use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use redis::AsyncCommands;
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, MutexGuard};
use tracing::{info, warn};

use crate::config::{RedisSettings, SourceConfig};
use crate::market_rules::MarketRulesSnapshot;
use crate::order_config::{
    ChaseParameterOverrides, ExecutionAlgorithm, ExecutionFamily, GridParameters,
    OrderParameterOverrides, OrderParameters, OrderStrategyView, PovParameters, TargetPosition,
    validate_exec_symbol, validate_strategy_name,
};

const POSITION_CLOSE_STRATEGY_NAME: &str = "SYSTEM_POSITION_CLOSE";
const EXEC_ORDER_RATE_LIMIT_PER_MIN_FIELD: &str = "exec_order_rate_limit_per_min";
const EXEC_ORDER_RATE_LIMIT_10S_FIELD: &str = "exec_order_rate_limit_10s";
const EXEC_ORDER_RATE_LIMIT_DEFAULTS_REFRESH: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredExecAlgorithmSwitch {
    from_family: String,
    to_family: String,
    state: String,
    requested_at_us: i64,
    updated_at_us: i64,
    #[serde(default)]
    positions: BTreeMap<String, f64>,
    #[serde(default)]
    inverse_notionals: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, Serialize)]
struct StoredBatchExecConfig<'a> {
    algorithm: ExecutionAlgorithm,
    pov: &'a PovParameters,
    #[serde(skip_serializing_if = "Option::is_none")]
    grid: Option<&'a GridParameters>,
    #[serde(skip_serializing_if = "Option::is_none")]
    twap_minutes: Option<i32>,
    single_order_usdt: f64,
    orders_per_batch: u32,
    max_batch: u32,
    maker_price_anchor: &'a str,
    tick_spacing: u32,
    batch_interval_ms: u32,
    maker_timeout_ms: u32,
    max_maker_requotes: u32,
    target_tolerance_usdt: f64,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    symbol_overrides: &'a BTreeMap<String, OrderParameterOverrides>,
    targets: &'a BTreeMap<String, TargetPosition>,
    updated_at_us: i64,
}

#[derive(Debug, Clone, Serialize)]
struct StoredChaseExecConfig<'a> {
    batch_floor_usdt: f64,
    max_batch: u32,
    max_open_batches: u32,
    maker_recenter_trigger_bps: f64,
    maker_amend_cooldown_ms: u32,
    maker_timeout_sec: u32,
    target_tolerance_usdt: f64,
    strategy_order_rate_limit_per_min: u32,
    strategy_order_rate_limit_10s: u32,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    symbol_overrides: &'a BTreeMap<String, ChaseParameterOverrides>,
    targets: &'a BTreeMap<String, TargetPosition>,
    updated_at_us: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExecStrategyTargetState {
    pub(crate) family: String,
    pub(crate) updated_at_us: i64,
    pub(crate) targets: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ExecTargetSnapshot {
    pub(crate) aggregate_targets: BTreeMap<String, f64>,
    pub(crate) strategies: BTreeMap<String, ExecStrategyTargetState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExecOrderRateLimits {
    pub source_id: String,
    pub exec_order_rate_limit_per_min: i32,
    pub exec_order_rate_limit_10s: i32,
}

#[derive(Clone)]
pub struct RedisRuntime {
    settings: Arc<RedisSettings>,
    inner: Arc<Mutex<RedisRuntimeInner>>,
    bnb_reserve_sources: Arc<std::sync::RwLock<std::collections::BTreeSet<String>>>,
    market_rules: Arc<std::sync::RwLock<BTreeMap<String, Arc<MarketRulesSnapshot>>>>,
    okx_unit_prefixes: Arc<std::sync::RwLock<Option<Arc<crate::target_proxy::OkxUnitPrefixes>>>>,
}

struct RedisRuntimeInner {
    client: redis::Client,
    connection: Option<ConnectionManager>,
    last_reconnect_error_at: Option<Instant>,
}

impl RedisRuntime {
    pub fn connect(settings: RedisSettings) -> Result<Self> {
        let client = redis::Client::open(settings.url.clone())
            .with_context(|| format!("invalid redis.url {}", settings.url))?;
        Ok(Self {
            settings: Arc::new(settings),
            bnb_reserve_sources: Arc::new(std::sync::RwLock::new(Default::default())),
            market_rules: Arc::new(std::sync::RwLock::new(Default::default())),
            okx_unit_prefixes: Arc::new(std::sync::RwLock::new(None)),
            inner: Arc::new(Mutex::new(RedisRuntimeInner {
                client,
                connection: None,
                last_reconnect_error_at: None,
            })),
        })
    }

    pub(crate) fn set_bnb_symbol_reserved(&self, source_id: &str, reserved: bool) {
        let mut sources = self
            .bnb_reserve_sources
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if reserved {
            sources.insert(source_id.into());
        } else {
            sources.remove(source_id);
        }
    }

    pub(crate) fn validate_cta_targets(
        &self,
        source_id: &str,
        targets: &BTreeMap<String, TargetPosition>,
    ) -> Result<()> {
        anyhow::ensure!(
            !self
                .bnb_reserve_sources
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .contains(source_id)
                || targets
                    .get(crate::bnb_auto::HEDGE_SYMBOL)
                    .is_none_or(|t| t.qty == 0.),
            "BNBUSDC is reserved for BNB reserve management on source {source_id}; ordinary CTA targets are forbidden"
        );
        Ok(())
    }

    pub fn spawn_keepalive(&self) {
        let runtime = self.clone();
        tokio::spawn(async move {
            loop {
                let sleep_ms = match runtime.keepalive().await {
                    Ok(()) => 5_000,
                    Err(error) => {
                        warn!(error = %error, "Manager Redis keepalive failed; reconnecting");
                        runtime.settings.reconnect_interval_ms.max(100)
                    }
                };
                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
            }
        });
    }

    pub fn spawn_exec_order_rate_limit_defaults(&self, sources: Vec<SourceConfig>) {
        let runtime = self.clone();
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(EXEC_ORDER_RATE_LIMIT_DEFAULTS_REFRESH);
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                timer.tick().await;
                runtime
                    .refresh_exec_order_rate_limit_defaults(&sources)
                    .await;
            }
        });
    }

    async fn refresh_exec_order_rate_limit_defaults(&self, sources: &[SourceConfig]) {
        for source in sources
            .iter()
            .filter(|source| source.enabled && default_exec_order_rate_limits(source).is_some())
        {
            if let Err(error) = self.load_exec_order_rate_limits(source).await {
                warn!(
                    source_id = source.id,
                    error = %error,
                    "Exec order rate limit defaults refresh failed; will retry"
                );
            }
        }
    }

    pub async fn publish_strategy(
        &self,
        source: &SourceConfig,
        strategy_name: &str,
        order_parameters: &OrderParameters,
        symbol_order_parameters: &BTreeMap<String, OrderParameters>,
        targets: &BTreeMap<String, TargetPosition>,
    ) -> Result<OrderStrategyView> {
        validate_strategy_name(strategy_name).map_err(anyhow::Error::msg)?;
        self.validate_cta_targets(&source.id, targets)?;
        self.publish_strategy_inner(
            source,
            strategy_name,
            order_parameters,
            symbol_order_parameters,
            targets,
        )
        .await
    }

    pub(crate) async fn publish_bnb_hedge(
        &self,
        source: &SourceConfig,
        parameters: &OrderParameters,
        targets: &BTreeMap<String, TargetPosition>,
    ) -> Result<OrderStrategyView> {
        anyhow::ensure!(
            (1..=2).contains(&targets.len())
                && targets.contains_key(crate::bnb_auto::HEDGE_SYMBOL)
                && targets
                    .iter()
                    .all(
                        |(symbol, t)| ((symbol == crate::bnb_auto::HEDGE_SYMBOL && t.qty <= 0.0)
                            || (symbol == "BNBUSDT" && t.qty == 0.0))
                            && t.qty.is_finite()
                            && t.signal == 0
                    ),
            "invalid BNB reserve target"
        );
        self.publish_strategy_inner(
            source,
            crate::bnb_auto::HEDGE_STRATEGY,
            parameters,
            &BTreeMap::new(),
            targets,
        )
        .await
    }

    async fn publish_strategy_inner(
        &self,
        source: &SourceConfig,
        strategy_name: &str,
        order_parameters: &OrderParameters,
        symbol_order_parameters: &BTreeMap<String, OrderParameters>,
        targets: &BTreeMap<String, TargetPosition>,
    ) -> Result<OrderStrategyView> {
        crate::order_config::validate_runtime_strategy_name(strategy_name)
            .map_err(anyhow::Error::msg)?;
        order_parameters.validate().map_err(anyhow::Error::msg)?;
        crate::exec_routing::validate_grid_account(
            source,
            order_parameters,
            symbol_order_parameters,
        )?;
        crate::exec_routing::validate_paced_targets(
            source,
            order_parameters,
            symbol_order_parameters,
            targets,
        )?;
        for (symbol, selected) in symbol_order_parameters {
            validate_exec_symbol(symbol).map_err(anyhow::Error::msg)?;
            selected.validate().map_err(anyhow::Error::msg)?;
            if selected.algorithm.family() != order_parameters.algorithm.family() {
                bail!(
                    "symbol {symbol} selects {} but the binding uses {}; symbol overrides must stay in one execution family",
                    selected.algorithm.as_str(),
                    order_parameters.algorithm.as_str()
                );
            }
        }
        if !matches!(
            source.venue.as_str(),
            "binance-futures"
                | "binance-coin-futures"
                | "okex-futures"
                | "bybit-futures"
                | "bitget-futures"
        ) {
            bail!("source {} has an unsupported Exec venue", source.id);
        }
        if matches!(
            strategy_name,
            "strategy_names" | "removed_strategy_names" | POSITION_CLOSE_STRATEGY_NAME
        ) {
            bail!("strategy_name is reserved");
        }
        let markets = crate::exec_routing::markets(source)?;
        for symbol in targets.keys().chain(symbol_order_parameters.keys()) {
            let market = crate::exec_routing::symbol_market(&source.venue, symbol)?;
            anyhow::ensure!(
                markets.iter().any(|venue| venue == market),
                "source {} does not support {market}",
                source.id
            );
        }

        let runtime_targets =
            filter_runtime_target_signals(order_parameters, symbol_order_parameters, targets);
        let family = order_parameters.algorithm.family();
        let (mut inner, deadline) = self.lock_for_request().await?;
        let stored = tokio::time::timeout_at(deadline, async {
            let connection = inner.connection(&self.settings).await?;
                let mut pipe = redis::pipe();
                pipe.atomic();
                let mut confirmations = Vec::new();
                let mut merged_overrides = serde_json::Map::new();
                let mut previous_version = None;
                for venue in &markets {
                    let key = format!("{}:{}:{}:{}", source.id, venue, family.redis_namespace(), strategy_name);
                    let current = load_stored_config(connection.get::<_, Option<String>>(&key).await?)?;
                    let version = current.as_ref().and_then(|payload| payload.get("updated_at_us")).and_then(serde_json::Value::as_i64);
                    previous_version = previous_version.max(version);
                }
                let updated_at_us = next_updated_at_us(previous_version);
                for venue in &markets {
                    let mut scoped_source = source.clone();
                    scoped_source.venue = venue.clone();
                    let source = &scoped_source;
                    let runtime_targets = runtime_targets.iter().filter(|(symbol, _)| {
                        crate::exec_routing::symbol_market(&source.venue, symbol).is_ok_and(|market| market == venue)
                    }).map(|(symbol, target)| (symbol.clone(), *target)).collect::<BTreeMap<_, _>>();
                    let symbol_order_parameters = symbol_order_parameters.iter().filter(|(symbol, _)| {
                        crate::exec_routing::symbol_market(&source.venue, symbol).is_ok_and(|market| market == venue)
                    }).map(|(symbol, parameters)| (symbol.clone(), parameters.clone())).collect::<BTreeMap<_, _>>();
                    // Cash namespaces also receive empty snapshots to clear old targets.
                    // Every present cash target was validated against its explicit template above.
                    let cash_base;
                    let order_parameters = if venue.ends_with("-margin") && order_parameters.algorithm == ExecutionAlgorithm::PacedTwap {
                        cash_base = OrderParameters { algorithm: ExecutionAlgorithm::Batch, ..order_parameters.clone() };
                        &cash_base
                    } else {
                        order_parameters
                    };
                    let prefix = format!(
                        "{}:{}:{}:",
                        source.id,
                        source.venue,
                        family.redis_namespace()
                    );
                    let config_key = format!("{prefix}{strategy_name}");
                    let index_key = format!("{prefix}strategy_names");
                    let removed_key = format!("{prefix}removed_strategy_names");
                    let removed = decode_strategy_names(
                        connection.get::<_, Option<String>>(&removed_key).await?,
                        "removed strategy index",
                    )?;
                    if removed.iter().any(|name| name == strategy_name) {
                        bail!("strategy removal already requested: {strategy_name}");
                    }

                    let mut names = decode_strategy_names(
                        connection.get::<_, Option<String>>(&index_key).await?,
                        "strategy index",
                    )?;
                    let opposite = family.opposite();
                    let opposite_prefix = format!(
                        "{}:{}:{}:",
                        source.id,
                        source.venue,
                        opposite.redis_namespace()
                    );
                    let opposite_names = decode_strategy_names(
                        connection
                            .get::<_, Option<String>>(format!("{opposite_prefix}strategy_names"))
                            .await?,
                        "opposite execution-family strategy index",
                    )?;
                    let switching = opposite_names.iter().any(|name| name == strategy_name);
                    let switch_index_key =
                        format!("{}:{}:exec_switch:strategy_names", source.id, source.venue);
                    let switch_key = format!(
                        "{}:{}:exec_switch:{}",
                        source.id, source.venue, strategy_name
                    );
                    let mut switch_names = decode_strategy_names(
                        connection
                            .get::<_, Option<String>>(&switch_index_key)
                            .await?,
                        "Exec algorithm switch index",
                    )?;
                    let existing_switch = connection.get::<_, Option<String>>(&switch_key).await?;
                    let reusable_completed_switch = if let Some(raw) = existing_switch.as_deref() {
                        let existing: StoredExecAlgorithmSwitch = serde_json::from_str(&raw)
                            .context("Exec algorithm switch is invalid JSON")?;
                        let expected_from = opposite.redis_namespace();
                        let expected_to = family.redis_namespace();
                        if existing.state != "completed"
                            && (existing.from_family != expected_from
                                || existing.to_family != expected_to)
                        {
                            bail!(
                                "algorithm switch already in progress for {strategy_name}: {} -> {} ({})",
                                existing.from_family,
                                existing.to_family,
                                existing.state
                            );
                        }
                        existing.state == "completed"
                    } else {
                        false
                    };
                    if switching && names.iter().any(|name| name == strategy_name) {
                        bail!(
                            "strategy {strategy_name} is active in both execution families; resolve the duplicate ownership before switching"
                        );
                    }
                    let symbol_overrides = symbol_order_parameters
                        .iter()
                        .filter_map(|(symbol, selected)| match family {
                            ExecutionFamily::BatchExec => {
                                let value =
                                    OrderParameterOverrides::from_templates(order_parameters, selected);
                                (!value.is_empty()).then_some((symbol.clone(), value))
                            }
                            ExecutionFamily::ChaseExec => None,
                        })
                        .collect::<BTreeMap<_, _>>();
                    let chase_symbol_overrides = symbol_order_parameters
                        .iter()
                        .filter_map(|(symbol, selected)| match family {
                            ExecutionFamily::BatchExec => None,
                            ExecutionFamily::ChaseExec => {
                                let value = ChaseParameterOverrides::from_templates(
                                    &order_parameters.chase,
                                    &selected.chase,
                                );
                                (!value.is_empty()).then_some((symbol.clone(), value))
                            }
                        })
                        .collect::<BTreeMap<_, _>>();
                    let encoded = match family {
                        ExecutionFamily::BatchExec => serde_json::to_string(&StoredBatchExecConfig {
                            algorithm: order_parameters.algorithm,
                            pov: &order_parameters.pov,
                            grid: (order_parameters.algorithm == ExecutionAlgorithm::Grid).then_some(&order_parameters.grid),
                            twap_minutes: (order_parameters.algorithm == ExecutionAlgorithm::PacedTwap).then_some(order_parameters.twap_minutes),
                            single_order_usdt: order_parameters.single_order_usdt,
                            orders_per_batch: order_parameters.orders_per_batch,
                            max_batch: order_parameters.max_batch,
                            maker_price_anchor: &order_parameters.maker_price_anchor,
                            tick_spacing: order_parameters.tick_spacing,
                            batch_interval_ms: order_parameters.batch_interval_ms,
                            maker_timeout_ms: order_parameters.maker_timeout_ms,
                            max_maker_requotes: order_parameters.max_maker_requotes,
                            target_tolerance_usdt: order_parameters.target_tolerance_usdt,
                            symbol_overrides: &symbol_overrides,
                            targets: &runtime_targets,
                            updated_at_us,
                        }),
                        ExecutionFamily::ChaseExec => serde_json::to_string(&StoredChaseExecConfig {
                            batch_floor_usdt: order_parameters.chase.batch_floor_usdt,
                            max_batch: order_parameters.chase.max_batch,
                            max_open_batches: order_parameters.chase.max_open_batches,
                            maker_recenter_trigger_bps: order_parameters
                                .chase
                                .maker_recenter_trigger_bps,
                            maker_amend_cooldown_ms: order_parameters.chase.maker_amend_cooldown_ms,
                            maker_timeout_sec: order_parameters.chase.maker_timeout_sec,
                            target_tolerance_usdt: order_parameters.chase.target_tolerance_usdt,
                            strategy_order_rate_limit_per_min: order_parameters
                                .chase
                                .strategy_order_rate_limit_per_min,
                            strategy_order_rate_limit_10s: order_parameters
                                .chase
                                .strategy_order_rate_limit_10s,
                            symbol_overrides: &chase_symbol_overrides,
                            targets: &runtime_targets,
                            updated_at_us,
                        }),
                    }
                    .context("failed to encode Exec Redis payload")?;
                    let expected: serde_json::Value = serde_json::from_str(&encoded)
                        .context("failed to decode encoded Exec Redis payload")?;

                    pipe.set(&config_key, &encoded);
                    if switching && (existing_switch.is_none() || reusable_completed_switch) {
                        if !switch_names.iter().any(|name| name == strategy_name) {
                            switch_names.push(strategy_name.to_string());
                            switch_names.sort();
                        }
                        let request = StoredExecAlgorithmSwitch {
                            from_family: opposite.redis_namespace().to_string(),
                            to_family: family.redis_namespace().to_string(),
                            state: "requested".to_string(),
                            requested_at_us: updated_at_us,
                            updated_at_us,
                            positions: BTreeMap::new(),
                            inverse_notionals: BTreeMap::new(),
                        };
                        pipe.set(
                            &switch_index_key,
                            serde_json::to_string(&switch_names)
                                .context("failed to encode Exec algorithm switch index")?,
                        )
                        .set(
                            &switch_key,
                            serde_json::to_string(&request)
                                .context("failed to encode Exec algorithm switch request")?,
                        );
                    } else if !switching && !names.iter().any(|name| name == strategy_name) {
                        names.push(strategy_name.to_string());
                        names.sort();
                        names.dedup();
                        pipe.set(
                            &index_key,
                            serde_json::to_string(&names)
                                .context("failed to encode Exec strategy index")?,
                        );
                    }
                    if let Some(overrides) = expected.get("symbol_overrides").and_then(serde_json::Value::as_object) {
                        merged_overrides.extend(overrides.clone());
                    }
                    confirmations.push((config_key, index_key, switch_key, switching, expected));
                }
                let _: () = pipe
                    .query_async(connection)
                    .await
                    .context("failed to commit Exec Redis write")?;

                for (config_key, index_key, switch_key, switching, expected) in confirmations {
                    let stored =
                        load_stored_config(connection.get::<_, Option<String>>(&config_key).await?)?
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "Redis write was not readable after save: {strategy_name}"
                                )
                            })?;
                    if stored != expected {
                        bail!("Redis write confirmation mismatched payload: {strategy_name}");
                    }
                    let confirmed_names = decode_strategy_names(
                        connection.get::<_, Option<String>>(&index_key).await?,
                        "strategy index",
                    )?;
                    if !switching && !confirmed_names.iter().any(|name| name == strategy_name) {
                        bail!("Redis write confirmation missing strategy index: {strategy_name}");
                    }
                    if switching {
                        let confirmed_switch: Option<String> = connection.get(&switch_key).await?;
                        if confirmed_switch.is_none() {
                            bail!("Redis write confirmation missing algorithm switch: {strategy_name}");
                        }
                    }
                }
                Ok(serde_json::json!({"updated_at_us": updated_at_us, "symbol_overrides": merged_overrides}))
        })
        .await;

        match stored {
            Ok(Ok(stored)) => {
                let updated_at_us = stored
                    .get("updated_at_us")
                    .and_then(serde_json::Value::as_i64)
                    .filter(|value| *value > 0)
                    .context("Redis write confirmation omitted updated_at_us")?;
                Ok(OrderStrategyView {
                    source_id: source.id.clone(),
                    strategy_name: strategy_name.to_string(),
                    order_parameters: order_parameters.clone(),
                    symbol_overrides: stored
                        .get("symbol_overrides")
                        .and_then(serde_json::Value::as_object)
                        .map(|values| {
                            values
                                .iter()
                                .map(|(symbol, value)| (symbol.clone(), value.clone()))
                                .collect()
                        })
                        .unwrap_or_default(),
                    updated_at_us: Some(updated_at_us),
                    target_count: targets.len(),
                    nonzero_target_count: targets
                        .values()
                        .filter(|target| target.qty.abs() > 0.0)
                        .count(),
                })
            }
            Ok(Err(error)) => {
                if is_redis_transport_error(&error) {
                    inner.connection = None;
                }
                Err(error)
            }
            Err(_) => {
                inner.connection = None;
                bail!(
                    "Redis request timed out after {}s",
                    self.settings.request_timeout_secs
                )
            }
        }
    }

    pub async fn request_strategy_removal(
        &self,
        source: &SourceConfig,
        strategy_name: &str,
        family: ExecutionFamily,
    ) -> Result<()> {
        validate_strategy_name(strategy_name).map_err(anyhow::Error::msg)?;
        let markets = crate::exec_routing::markets(source)?;
        let (mut inner, deadline) = self.lock_for_request().await?;
        let removed = tokio::time::timeout_at(deadline, async {
            let connection = inner.connection(&self.settings).await?;
            let mut pipe = redis::pipe();
            pipe.atomic();
            for venue in &markets {
                let mut scoped_source = source.clone();
                scoped_source.venue = venue.clone();
                let source = &scoped_source;
                let prefix = format!(
                    "{}:{}:{}:",
                    source.id,
                    source.venue,
                    family.redis_namespace()
                );
                let index_key = format!("{prefix}strategy_names");
                let removed_key = format!("{prefix}removed_strategy_names");
                let mut names = decode_strategy_names(
                    connection.get::<_, Option<String>>(&index_key).await?,
                    "strategy index",
                )?;
                let mut removed = decode_strategy_names(
                    connection.get::<_, Option<String>>(&removed_key).await?,
                    "removed strategy index",
                )?;
                names.retain(|name| name != strategy_name);
                if !removed.iter().any(|name| name == strategy_name) {
                    removed.push(strategy_name.to_string());
                    removed.sort();
                }
                pipe.set(
                    &index_key,
                    serde_json::to_string(&names)
                        .context("failed to encode Exec strategy index")?,
                )
                .set(
                    &removed_key,
                    serde_json::to_string(&removed)
                        .context("failed to encode removed Exec strategy index")?,
                );
            }
            let _: () = pipe
                .query_async(connection)
                .await
                .context("failed to request Exec strategy removal")?;
            Ok(())
        })
        .await;
        match removed {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                if is_redis_transport_error(&error) {
                    inner.connection = None;
                }
                Err(error)
            }
            Err(_) => {
                inner.connection = None;
                bail!(
                    "Redis request timed out after {}s",
                    self.settings.request_timeout_secs
                )
            }
        }
    }

    pub async fn load_exec_order_rate_limits(
        &self,
        source: &SourceConfig,
    ) -> Result<ExecOrderRateLimits> {
        self.exec_order_rate_limits(source, None).await
    }

    pub async fn save_exec_order_rate_limits(
        &self,
        source: &SourceConfig,
        limit_per_min: i32,
        limit_10s: i32,
    ) -> Result<ExecOrderRateLimits> {
        if limit_per_min < 0 || limit_10s < 0 {
            bail!("Exec order rate limits must be non-negative");
        }
        self.exec_order_rate_limits(source, Some((limit_per_min, limit_10s)))
            .await
    }

    async fn exec_order_rate_limits(
        &self,
        source: &SourceConfig,
        update: Option<(i32, i32)>,
    ) -> Result<ExecOrderRateLimits> {
        let key = exec_risk_params_key(source);
        let (mut inner, deadline) = self.lock_for_request().await?;
        let loaded = tokio::time::timeout_at(deadline, async {
            let connection = inner.connection(&self.settings).await?;
            let defaults = default_exec_order_rate_limits(source);
            if defaults.is_none()
                && !connection
                    .exists::<_, bool>(&key)
                    .await
                    .with_context(|| format!("check Redis Exec risk params key {key}"))?
            {
                bail!("Redis Exec risk params hash does not exist: {key}");
            }
            let mut pipe = redis::pipe();
            pipe.atomic();
            // HSETNX preserves explicit settings (including zero) and any
            // concurrent operator write. Never replace a whole risk hash.
            if let Some((limit_per_min, limit_10s)) = defaults {
                pipe.cmd("HSETNX")
                    .arg(&key)
                    .arg(EXEC_ORDER_RATE_LIMIT_PER_MIN_FIELD)
                    .arg(limit_per_min)
                    .ignore()
                    .cmd("HSETNX")
                    .arg(&key)
                    .arg(EXEC_ORDER_RATE_LIMIT_10S_FIELD)
                    .arg(limit_10s)
                    .ignore();
            }
            if let Some((limit_per_min, limit_10s)) = update {
                pipe.cmd("HSET")
                    .arg(&key)
                    .arg(EXEC_ORDER_RATE_LIMIT_PER_MIN_FIELD)
                    .arg(limit_per_min)
                    .arg(EXEC_ORDER_RATE_LIMIT_10S_FIELD)
                    .arg(limit_10s)
                    .ignore();
            }
            pipe.cmd("HMGET")
                .arg(&key)
                .arg(EXEC_ORDER_RATE_LIMIT_PER_MIN_FIELD)
                .arg(EXEC_ORDER_RATE_LIMIT_10S_FIELD);
            let (values,): (Vec<Option<String>>,) = pipe
                .query_async(connection)
                .await
                .with_context(|| format!("load Redis Exec order rate limits key {key}"))?;
            if values.len() != 2 {
                bail!("Redis Exec order rate limit response has invalid field count");
            }
            Ok(ExecOrderRateLimits {
                source_id: source.id.clone(),
                exec_order_rate_limit_per_min: parse_exec_order_rate_limit(
                    values[0].as_deref(),
                    EXEC_ORDER_RATE_LIMIT_PER_MIN_FIELD,
                )?,
                exec_order_rate_limit_10s: parse_exec_order_rate_limit(
                    values[1].as_deref(),
                    EXEC_ORDER_RATE_LIMIT_10S_FIELD,
                )?,
            })
        })
        .await;
        match loaded {
            Ok(Ok(limits)) => Ok(limits),
            Ok(Err(error)) => {
                if is_redis_transport_error(&error) {
                    inner.connection = None;
                }
                Err(error)
            }
            Err(_) => {
                inner.connection = None;
                bail!(
                    "Redis Exec order rate limit request timed out after {}s",
                    self.settings.request_timeout_secs
                )
            }
        }
    }

    /// Read-only diagnostics published by the opt-in Exec leverage worker.
    pub(crate) async fn load_exec_leverage_guard(
        &self,
        source: &SourceConfig,
    ) -> Result<Option<serde_json::Value>> {
        if source.venue != "binance-futures" {
            return Ok(None);
        }
        let (mut inner, deadline) = self.lock_for_request().await?;
        let loaded = tokio::time::timeout_at(deadline, async {
            let connection = inner.connection(&self.settings).await?;
            let key = format!("{}:{}:exec_leverage_guard", source.id, source.venue);
            let raw: Option<String> = connection.get(key).await?;
            raw.map(|s| serde_json::from_str(&s).context("invalid Exec leverage diagnostics"))
                .transpose()
        })
        .await;
        match loaded {
            Ok(result) => result,
            Err(_) => {
                inner.connection = None;
                bail!("Exec leverage diagnostics Redis timeout");
            }
        }
    }

    /// Load both the account aggregate and the per-strategy versions that Exec
    /// must acknowledge in its Viz state.
    pub(crate) async fn load_exec_target_snapshot(
        &self,
        source: &SourceConfig,
    ) -> Result<ExecTargetSnapshot> {
        let markets = crate::exec_routing::markets(source)?;
        let (mut inner, deadline) = self.lock_for_request().await?;
        let loaded = tokio::time::timeout_at(deadline, async {
            let connection = inner.connection(&self.settings).await?;
            let mut snapshot = ExecTargetSnapshot::default();
            for venue in &markets {
                for family in [ExecutionFamily::BatchExec, ExecutionFamily::ChaseExec] {
                    let prefix = format!("{}:{}:{}:", source.id, venue, family.redis_namespace());
                    let index_key = format!("{prefix}strategy_names");
                    let names = decode_strategy_names(
                        connection.get::<_, Option<String>>(&index_key).await?,
                        "strategy index",
                    )?;
                    for name in &names {
                        let config_key = format!("{prefix}{name}");
                        let raw = connection
                            .get::<_, Option<String>>(&config_key)
                            .await?
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "{} strategy config missing in Redis: {name}",
                                    family.redis_namespace()
                                )
                            })?;
                        let stored: serde_json::Value =
                            serde_json::from_str(&raw).with_context(|| {
                                format!(
                                    "{} Redis config is not valid JSON: {name}",
                                    family.redis_namespace()
                                )
                            })?;
                        let strategy = decode_exec_strategy_target_state(
                            family.redis_namespace(),
                            name,
                            &stored,
                        )?;
                        for (symbol, qty) in &strategy.targets {
                            *snapshot
                                .aggregate_targets
                                .entry(symbol.clone())
                                .or_insert(0.0) += qty;
                        }
                        if let Some(existing) = snapshot.strategies.get_mut(name) {
                            anyhow::ensure!(
                                existing.family == strategy.family,
                                "Exec strategy is indexed by multiple execution families: {name}"
                            );
                            existing.updated_at_us =
                                existing.updated_at_us.min(strategy.updated_at_us);
                            for (symbol, qty) in strategy.targets {
                                anyhow::ensure!(
                                    existing.targets.insert(symbol.clone(), qty).is_none(),
                                    "Exec target is duplicated across markets: {name}/{symbol}"
                                );
                            }
                        } else {
                            snapshot.strategies.insert(name.clone(), strategy);
                        }
                    }
                }
            }
            Ok(snapshot)
        })
        .await;
        match loaded {
            Ok(Ok(snapshot)) => Ok(snapshot),
            Ok(Err(error)) => {
                if is_redis_transport_error(&error) {
                    inner.connection = None;
                }
                Err(error)
            }
            Err(_) => {
                inner.connection = None;
                bail!(
                    "Redis request timed out after {}s",
                    self.settings.request_timeout_secs
                )
            }
        }
    }

    pub async fn publish_market_rules(
        &self,
        source: &SourceConfig,
        snapshot: &MarketRulesSnapshot,
    ) -> Result<()> {
        snapshot.validate()?;
        if source.venue != snapshot.venue {
            bail!(
                "market-rules venue mismatch for source {}: source={} snapshot={}",
                source.id,
                source.venue,
                snapshot.venue
            );
        }

        let key = format!("{}:{}:market_rules", source.id, source.venue);
        let encoded = serde_json::to_string(snapshot).context("encode market-rules snapshot")?;
        let (mut inner, deadline) = self.lock_for_request().await?;
        let stored = tokio::time::timeout_at(deadline, async {
            let connection = inner.connection(&self.settings).await?;
            connection
                .set::<_, _, ()>(&key, &encoded)
                .await
                .with_context(|| format!("write Redis market-rules key {key}"))?;
            connection
                .get::<_, Option<String>>(&key)
                .await
                .with_context(|| format!("confirm Redis market-rules key {key}"))
        })
        .await;

        match stored {
            Ok(Ok(Some(stored))) if stored == encoded => {
                // Proxy and Exec consume the same fully confirmed snapshot.
                self.market_rules
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key, Arc::new(snapshot.clone()));
                Ok(())
            }
            Ok(Ok(Some(_))) => bail!("Redis market-rules confirmation mismatched: {key}"),
            Ok(Ok(None)) => bail!("Redis market-rules key missing after write: {key}"),
            Ok(Err(error)) => {
                if is_redis_transport_error(&error) {
                    inner.connection = None;
                }
                Err(error)
            }
            Err(_) => {
                inner.connection = None;
                bail!(
                    "Redis market-rules request timed out after {}s",
                    self.settings.request_timeout_secs
                )
            }
        }
    }

    pub(crate) fn update_okx_unit_prefixes(&self, snapshot: crate::target_proxy::OkxUnitPrefixes) {
        *self
            .okx_unit_prefixes
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(snapshot));
    }

    pub(crate) fn project_targets(
        &self,
        source: &SourceConfig,
        targets: &BTreeMap<String, TargetPosition>,
        shares: f64,
    ) -> Result<Option<crate::target_proxy::TargetProjection>> {
        if targets.keys().any(|s| s.contains(':')) {
            return crate::target_proxy::project_cross_spread(
                source,
                targets,
                shares,
                next_updated_at_us(None),
            )
            .map(Some);
        }
        let Some(config) = &source.target_proxy else {
            return Ok(None);
        };
        if config.auto_binance_unit_prefixes
            && !targets
                .keys()
                .any(|symbol| crate::target_proxy::okx_unit_prefix_candidate(symbol).is_some())
        {
            return Ok(None);
        }
        config.validate(&source.venue)?;
        let key = format!("{}:{}:market_rules", source.id, source.venue);
        let snapshot = self
            .market_rules
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
            .with_context(|| {
                format!(
                    "{} target_proxy market-rules cache is loading; retry after refresh",
                    source.id
                )
            })?;
        let prefixes = self
            .okx_unit_prefixes
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        crate::target_proxy::project(
            config,
            &snapshot,
            prefixes.as_deref(),
            targets,
            shares,
            next_updated_at_us(None),
        )
        .map(Some)
    }

    async fn lock_for_request(
        &self,
    ) -> Result<(MutexGuard<'_, RedisRuntimeInner>, tokio::time::Instant)> {
        // One deadline covers queueing, connecting and I/O. Reading the timeout
        // must not itself wait behind the connection being timed out.
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.settings.request_timeout_secs);
        let inner = tokio::time::timeout_at(deadline, self.inner.lock())
            .await
            .context("Redis connection lock wait timed out")?;
        Ok((inner, deadline))
    }

    async fn keepalive(&self) -> Result<()> {
        let (mut inner, deadline) = self.lock_for_request().await?;
        let result = tokio::time::timeout_at(deadline, async {
            let connection = inner.connection(&self.settings).await?;
            redis::cmd("PING")
                .query_async::<String>(connection)
                .await
                .context("Manager Redis keepalive failed")?;
            Ok(())
        })
        .await
        .context("Manager Redis keepalive timed out")
        .and_then(|result| result);
        if result.is_err() {
            inner.connection = None;
        }
        result
    }
}

fn decode_exec_strategy_target_state(
    family: &str,
    strategy_name: &str,
    stored: &serde_json::Value,
) -> Result<ExecStrategyTargetState> {
    let updated_at_us = stored
        .get("updated_at_us")
        .and_then(serde_json::Value::as_i64)
        .filter(|value| *value > 0)
        .with_context(|| {
            format!("{family} Redis config has invalid updated_at_us: {strategy_name}")
        })?;
    let raw_targets = stored
        .get("targets")
        .and_then(serde_json::Value::as_object)
        .with_context(|| format!("{family} Redis config has invalid targets: {strategy_name}"))?;
    let mut targets = BTreeMap::new();
    for (symbol, target) in raw_targets {
        validate_exec_symbol(symbol).map_err(anyhow::Error::msg)?;
        let parsed: TargetPosition = serde_json::from_value(target.clone()).with_context(|| {
            format!("{family} Redis config has invalid target quantity: {strategy_name}/{symbol}")
        })?;
        let qty = parsed.qty;
        targets.insert(symbol.clone(), qty);
    }
    Ok(ExecStrategyTargetState {
        family: family.to_string(),
        updated_at_us,
        targets,
    })
}

fn is_redis_transport_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<redis::RedisError>().is_some())
}

impl RedisRuntimeInner {
    async fn connection(&mut self, settings: &RedisSettings) -> Result<&mut ConnectionManager> {
        if self.connection.is_none() {
            let timeout = Duration::from_secs(settings.request_timeout_secs);
            // Retry on the next bounded request/heartbeat rather than hide
            // backoff and an unbounded handshake behind the shared mutex.
            let config = ConnectionManagerConfig::new()
                .set_number_of_retries(0)
                .set_connection_timeout(timeout)
                .set_response_timeout(timeout);
            match ConnectionManager::new_with_config(self.client.clone(), config).await {
                Ok(connection) => {
                    info!("Manager Redis long connection ready");
                    self.connection = Some(connection);
                    self.last_reconnect_error_at = None;
                }
                Err(error) => {
                    let now = Instant::now();
                    let should_log = self.last_reconnect_error_at.is_none_or(|previous| {
                        now.duration_since(previous)
                            >= Duration::from_millis(settings.reconnect_interval_ms)
                    });
                    if should_log {
                        warn!(
                            error = %error,
                            "Manager Redis reconnect failed; will retry on next publish"
                        );
                        self.last_reconnect_error_at = Some(now);
                    }
                    return Err(error).context("failed to open Manager Redis long connection");
                }
            }
        }
        self.connection
            .as_mut()
            .context("Manager Redis connection missing after reconnect")
    }
}

fn next_updated_at_us(current: Option<i64>) -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or(1);
    match current.filter(|value| *value > 0) {
        Some(current) => now.max(current.saturating_add(1)),
        None => now.max(1),
    }
}

fn decode_strategy_names(raw: Option<String>, label: &str) -> Result<Vec<String>> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let names: Vec<String> =
        serde_json::from_str(&raw).with_context(|| format!("{label} is not valid JSON"))?;
    let mut seen = BTreeMap::new();
    for name in names {
        crate::order_config::validate_runtime_strategy_name(&name).map_err(anyhow::Error::msg)?;
        if seen.insert(name.clone(), ()).is_some() {
            bail!("{label} contains duplicate names");
        }
    }
    Ok(seen.into_keys().collect())
}

fn load_stored_config(raw: Option<String>) -> Result<Option<serde_json::Value>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    serde_json::from_str(&raw).context("Redis value is not valid JSON")
}

fn exec_risk_params_key(source: &SourceConfig) -> String {
    format!("{}:{}:pre_trade_risk_params", source.id, source.venue)
}

fn default_exec_order_rate_limits(source: &SourceConfig) -> Option<(i32, i32)> {
    match source.venue.as_str() {
        // Binance USD-M exchangeInfo ORDERS limits, confirmed 2026-11-11.
        "binance-futures" => Some((1_200, 300)),
        _ => None,
    }
}

fn parse_exec_order_rate_limit(raw: Option<&str>, field: &str) -> Result<i32> {
    let Some(raw) = raw else {
        return Ok(0);
    };
    let value = raw
        .parse::<i64>()
        .with_context(|| format!("Redis {field} is not an integer"))?;
    i32::try_from(value)
        .ok()
        .filter(|value| *value >= 0)
        .with_context(|| format!("Redis {field} must be in 0..={}", i32::MAX))
}

pub(crate) fn filter_runtime_target_signals(
    order_parameters: &OrderParameters,
    symbol_order_parameters: &BTreeMap<String, OrderParameters>,
    targets: &BTreeMap<String, TargetPosition>,
) -> BTreeMap<String, TargetPosition> {
    targets
        .iter()
        .map(|(symbol, target)| {
            let signal_execution_enabled = symbol_order_parameters
                .get(symbol)
                .unwrap_or(order_parameters)
                .signal_execution_enabled;
            let target = if signal_execution_enabled {
                *target
            } else {
                TargetPosition {
                    clear: target.clear,
                    qty: target.qty,
                    signal: 0,
                }
            };
            (symbol.clone(), target)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn clear_survives_scaling_runtime_filter_and_readback() {
        let request: crate::strategy_catalog::SavePositionStrategyRequest =
            serde_json::from_value(serde_json::json!({
            "strategy_name":"cta_recovered", "targets":{
                "BTCUSDT":{"qty":"clear","signal":-1},
                "ETHUSDT":{"qty":2.0,"signal":1},
                "SOLUSDT":{"qty":0.0,"signal":0}}}))
            .unwrap();
        crate::strategy_catalog::validate_targets(&request.targets).unwrap();
        let mut parameters = valid_parameters();
        parameters.signal_execution_enabled = false;
        for shares in [0.0, 1.0, 3.0] {
            let scaled = crate::strategy_catalog::scale_targets(&request.targets, shares);
            let runtime = filter_runtime_target_signals(&parameters, &BTreeMap::new(), &scaled);
            let encoded = serde_json::to_value(&runtime).unwrap();
            assert_eq!(encoded["BTCUSDT"]["qty"], "clear");
            assert_eq!(encoded["BTCUSDT"]["signal"], 0);
            assert_eq!(encoded["ETHUSDT"]["qty"], 2.0 * shares);
            assert_eq!(encoded["SOLUSDT"]["qty"], 0.0);
            let state = decode_exec_strategy_target_state(
                "batch_exec",
                "cta_recovered",
                &serde_json::json!({
                "updated_at_us":100,"targets":encoded}),
            )
            .unwrap();
            assert_eq!(state.targets["BTCUSDT"], 0.0);
            assert_eq!(state.targets["ETHUSDT"], 2.0 * shares);
        }
    }

    #[test]
    fn bnbusdc_reservation_is_shared_and_source_scoped_and_allows_clear() {
        let runtime = RedisRuntime::connect(RedisSettings::default()).unwrap();
        let targets = BTreeMap::from([(
            "BNBUSDC".into(),
            TargetPosition {
                clear: false,
                qty: 1.,
                signal: 0,
            },
        )]);
        assert!(runtime.validate_cta_targets("trade03", &targets).is_ok());
        runtime.set_bnb_symbol_reserved("trade03", true);
        assert!(
            runtime
                .clone()
                .validate_cta_targets("trade03", &targets)
                .is_err()
        );
        assert!(runtime.validate_cta_targets("trade04", &targets).is_ok());
        let zero = BTreeMap::from([(
            "BNBUSDC".into(),
            TargetPosition {
                clear: false,
                qty: 0.,
                signal: 0,
            },
        )]);
        assert!(runtime.validate_cta_targets("trade03", &zero).is_ok());
        runtime.set_bnb_symbol_reserved("trade03", false);
        assert!(
            runtime
                .clone()
                .validate_cta_targets("trade03", &targets)
                .is_ok()
        );
    }

    fn valid_parameters() -> OrderParameters {
        OrderParameters {
            single_order_usdt: 100.0,
            orders_per_batch: 3,
            max_batch: 20,
            maker_price_anchor: "own_best".to_string(),
            tick_spacing: 1,
            batch_interval_ms: 500,
            maker_timeout_ms: 1_000,
            max_maker_requotes: 2,
            target_tolerance_usdt: 10.0,
            ..OrderParameters::default()
        }
    }

    struct RedisTestServer {
        child: std::process::Child,
        dir: tempfile::TempDir,
        port: u16,
    }

    impl Drop for RedisTestServer {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    // Starts its own loopback server; never connects to a deployed Redis.
    async fn isolated_redis() -> (
        RedisTestServer,
        RedisRuntime,
        redis::aio::MultiplexedConnection,
        SourceConfig,
    ) {
        use std::net::TcpListener;
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let child = start_test_redis(dir.path(), port);
        let server = RedisTestServer { child, dir, port };
        let url = format!("redis://127.0.0.1:{port}/0");
        let client = redis::Client::open(url.clone()).unwrap();
        let mut connection = None;
        for _ in 0..100 {
            if let Ok(value) = client.get_multiplexed_async_connection().await {
                connection = Some(value);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let connection = connection.expect("isolated Redis startup");
        let runtime = RedisRuntime::connect(RedisSettings {
            url,
            ..Default::default()
        })
        .unwrap();
        let source: SourceConfig = toml::from_str(&format!(
            "id='fixture_um'\naccount='fixture'\nvenue='binance-futures'\nrocksdb_path='{}'\n",
            server.dir.path().join("um/data/persist_manager").display()
        ))
        .unwrap();
        (server, runtime, connection, source)
    }

    fn start_test_redis(dir: &std::path::Path, port: u16) -> std::process::Child {
        use std::process::{Command, Stdio};
        let executable = std::env::var("EXEC_REDIS_TEST_SERVER_BIN")
            .expect("set the isolated test server binary");
        Command::new(executable)
            .args([
                "--bind",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--save",
                "",
                "--appendonly",
                "no",
                "--dir",
                dir.to_str().unwrap(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn reconnect_test_source() -> SourceConfig {
        toml::from_str(
            "id='reconnect_fixture'\naccount='fixture'\nvenue='binance-futures'\nrocksdb_path='/fixture/persist_manager'\n",
        )
        .unwrap()
    }

    #[tokio::test]
    async fn redis_request_deadline_includes_waiting_for_connection_lock() {
        let runtime = RedisRuntime::connect(RedisSettings {
            url: "redis://127.0.0.1:1/0".into(),
            request_timeout_secs: 1,
            ..Default::default()
        })
        .unwrap();
        let guard = runtime.inner.lock().await;
        let source = reconnect_test_source();
        let result = tokio::time::timeout(
            Duration::from_millis(2500),
            runtime.load_exec_order_rate_limits(&source),
        )
        .await;
        drop(guard);
        assert!(
            result.is_ok(),
            "Redis lock wait escaped the request deadline"
        );
        assert!(result.unwrap().is_err());
    }

    #[tokio::test]
    async fn redis_request_deadline_includes_stalled_connection_handshake() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let runtime = RedisRuntime::connect(RedisSettings {
            url: format!("redis://{address}/0"),
            request_timeout_secs: 1,
            ..Default::default()
        })
        .unwrap();
        let source = reconnect_test_source();
        let result = tokio::time::timeout(
            Duration::from_millis(2500),
            runtime.load_exec_order_rate_limits(&source),
        )
        .await;
        server.abort();
        assert!(
            result.is_ok(),
            "Redis handshake escaped the request deadline"
        );
        assert!(result.unwrap().is_err());
        assert!(
            runtime.inner.try_lock().is_ok(),
            "Redis connection lock leaked"
        );
    }

    #[tokio::test]
    #[ignore = "requires EXEC_REDIS_TEST_SERVER_BIN pointing to a local redis-server binary"]
    async fn redis_reconnect_recovers_after_unresponsive_heartbeat() {
        let (_server, runtime, mut control, source) = isolated_redis().await;
        let runtime = RedisRuntime::connect(RedisSettings {
            request_timeout_secs: 1,
            ..runtime.settings.as_ref().clone()
        })
        .unwrap();
        runtime.keepalive().await.unwrap();
        let _: () = redis::cmd("CLIENT")
            .arg("PAUSE")
            .arg(2_000)
            .arg("ALL")
            .query_async(&mut control)
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_millis(2500), runtime.keepalive())
            .await
            .expect("heartbeat escaped its deadline");
        assert!(result.is_err());
        assert!(runtime.inner.try_lock().unwrap().connection.is_none());
        tokio::time::sleep(Duration::from_millis(1250)).await;
        runtime.keepalive().await.unwrap();
        runtime.load_exec_order_rate_limits(&source).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires EXEC_REDIS_TEST_SERVER_BIN pointing to a local redis-server binary"]
    async fn redis_reconnect_publishes_after_server_restart_without_replaying_old_targets() {
        let (mut server, runtime, _control, source) = isolated_redis().await;
        let runtime = RedisRuntime::connect(RedisSettings {
            request_timeout_secs: 1,
            ..runtime.settings.as_ref().clone()
        })
        .unwrap();
        let parameters = valid_parameters();
        let targets = |qty| {
            BTreeMap::from([(
                "BTCUSDT".to_owned(),
                TargetPosition {
                    qty,
                    signal: 0,
                    clear: false,
                },
            )])
        };
        runtime
            .publish_strategy_inner(
                &source,
                "reconnect",
                &parameters,
                &BTreeMap::new(),
                &targets(0.1),
            )
            .await
            .unwrap();
        server.child.kill().unwrap();
        server.child.wait().unwrap();
        let result = tokio::time::timeout(
            Duration::from_millis(2500),
            runtime.publish_strategy_inner(
                &source,
                "reconnect",
                &parameters,
                &BTreeMap::new(),
                &targets(0.2),
            ),
        )
        .await
        .expect("failed publication escaped its deadline");
        assert!(result.is_err());
        server.child = start_test_redis(server.dir.path(), server.port);
        for attempt in 0..100 {
            if runtime.keepalive().await.is_ok() {
                break;
            }
            assert!(attempt < 99, "Redis did not reconnect after restart");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        runtime
            .publish_strategy_inner(
                &source,
                "reconnect",
                &parameters,
                &BTreeMap::new(),
                &targets(0.3),
            )
            .await
            .unwrap();
        let actual = runtime.load_exec_target_snapshot(&source).await.unwrap();
        assert_eq!(actual.strategies["reconnect"].targets["BTCUSDT"], 0.3);
    }

    #[tokio::test]
    #[ignore = "requires EXEC_REDIS_TEST_SERVER_BIN pointing to a local redis-server binary"]
    async fn exec_order_rate_limit_defaults_repair_only_missing_fields() {
        let (_server, runtime, mut connection, source) = isolated_redis().await;
        let key = exec_risk_params_key(&source);
        let limits = runtime.load_exec_order_rate_limits(&source).await.unwrap();
        assert_eq!(limits.exec_order_rate_limit_per_min, 1_200);
        assert_eq!(limits.exec_order_rate_limit_10s, 300);

        let _: () = connection
            .hset(&key, "max_pending_limit_orders", 17)
            .await
            .unwrap();
        let _: () = connection
            .hset(&key, EXEC_ORDER_RATE_LIMIT_PER_MIN_FIELD, 0)
            .await
            .unwrap();
        let _: i64 = connection
            .hdel(&key, EXEC_ORDER_RATE_LIMIT_10S_FIELD)
            .await
            .unwrap();
        let limits = runtime.load_exec_order_rate_limits(&source).await.unwrap();
        assert_eq!(limits.exec_order_rate_limit_per_min, 0);
        assert_eq!(limits.exec_order_rate_limit_10s, 300);
        assert_eq!(
            connection
                .hget::<_, _, i32>(&key, "max_pending_limit_orders")
                .await
                .unwrap(),
            17
        );

        let _: () = connection
            .hset(&key, EXEC_ORDER_RATE_LIMIT_10S_FIELD, 37)
            .await
            .unwrap();
        let _: i64 = connection
            .hdel(&key, EXEC_ORDER_RATE_LIMIT_PER_MIN_FIELD)
            .await
            .unwrap();
        let limits = runtime.load_exec_order_rate_limits(&source).await.unwrap();
        assert_eq!(limits.exec_order_rate_limit_per_min, 1_200);
        assert_eq!(limits.exec_order_rate_limit_10s, 37);

        let _: i64 = connection.del(&key).await.unwrap();
        let saved = runtime
            .save_exec_order_rate_limits(&source, 401, 0)
            .await
            .unwrap();
        assert_eq!(saved.exec_order_rate_limit_per_min, 401);
        assert_eq!(saved.exec_order_rate_limit_10s, 0);

        let operator_limits = [
            (EXEC_ORDER_RATE_LIMIT_PER_MIN_FIELD, 401),
            (EXEC_ORDER_RATE_LIMIT_10S_FIELD, 0),
        ];
        for _ in 0..10 {
            let _: i64 = connection.del(&key).await.unwrap();
            let (read, saved): (_, redis::RedisResult<()>) = tokio::join!(
                runtime.load_exec_order_rate_limits(&source),
                connection.hset_multiple(&key, &operator_limits),
            );
            read.unwrap();
            saved.unwrap();
            let limits = runtime.load_exec_order_rate_limits(&source).await.unwrap();
            assert_eq!(limits.exec_order_rate_limit_per_min, 401);
            assert_eq!(limits.exec_order_rate_limit_10s, 0);
        }

        let _: () = connection
            .hset(&key, EXEC_ORDER_RATE_LIMIT_PER_MIN_FIELD, "invalid")
            .await
            .unwrap();
        assert!(runtime.load_exec_order_rate_limits(&source).await.is_err());
        assert_eq!(
            connection
                .hget::<_, _, String>(&key, EXEC_ORDER_RATE_LIMIT_PER_MIN_FIELD)
                .await
                .unwrap(),
            "invalid"
        );

        let mut wrong_type = source.clone();
        wrong_type.id = "wrong_type".into();
        let wrong_key = exec_risk_params_key(&wrong_type);
        let _: () = connection.set(&wrong_key, "preserve").await.unwrap();
        let mut disabled = source.clone();
        disabled.id = "disabled".into();
        disabled.enabled = false;
        let mut other_venue = source.clone();
        other_venue.id = "coin_m".into();
        other_venue.venue = "binance-coin-futures".into();
        let _: i64 = connection.del(&key).await.unwrap();
        runtime
            .refresh_exec_order_rate_limit_defaults(&[
                wrong_type,
                disabled.clone(),
                other_venue.clone(),
                source.clone(),
            ])
            .await;
        assert_eq!(
            connection.get::<_, String>(&wrong_key).await.unwrap(),
            "preserve"
        );
        assert!(
            !connection
                .exists::<_, bool>(exec_risk_params_key(&disabled))
                .await
                .unwrap()
        );
        assert!(
            !connection
                .exists::<_, bool>(exec_risk_params_key(&other_venue))
                .await
                .unwrap()
        );
        assert!(
            runtime
                .load_exec_order_rate_limits(&other_venue)
                .await
                .is_err()
        );
        let limits = runtime.load_exec_order_rate_limits(&source).await.unwrap();
        assert_eq!(limits.exec_order_rate_limit_per_min, 1_200);
        assert_eq!(limits.exec_order_rate_limit_10s, 300);
    }

    #[tokio::test]
    #[ignore = "requires EXEC_REDIS_TEST_SERVER_BIN pointing to a local redis-server binary"]
    async fn independent_market_publish_switch_and_removal_never_cross_sources() {
        let (server, runtime, mut connection, source) = isolated_redis().await;
        let dir = &server.dir;
        let mut coin_source = source.clone();
        coin_source.id = "fixture_cm".into();
        coin_source.venue = "binance-coin-futures".into();
        coin_source.rocksdb_path = dir.path().join("cm/data/persist_manager");
        let mut parameters = valid_parameters();
        let mut coin_parameters = parameters.clone();
        coin_parameters.single_order_usdt = 250.0;
        let overrides = BTreeMap::from([("BTCUSD".into(), coin_parameters)]);
        let targets = BTreeMap::from([
            (
                "BTCUSDT".into(),
                TargetPosition {
                    clear: false,
                    qty: 0.2,
                    signal: 1,
                },
            ),
            (
                "BTCUSDC".into(),
                TargetPosition {
                    clear: false,
                    qty: 0.3,
                    signal: 0,
                },
            ),
            (
                "BTCUSD".into(),
                TargetPosition {
                    clear: false,
                    qty: 0.01,
                    signal: -1,
                },
            ),
        ]);
        assert!(
            runtime
                .publish_strategy(&source, "mixed", &parameters, &overrides, &targets)
                .await
                .is_err()
        );
        let keys: Vec<String> = connection.keys("fixture_*:*").await.unwrap();
        assert!(
            keys.is_empty(),
            "wrong-market targets must not write any keys"
        );
        for (id, venue, qty) in [
            ("fixture_bybit", "bybit-futures", 0.1),
            ("fixture_bitget", "bitget-futures", 0.2),
        ] {
            let mut uta = source.clone();
            uta.id = id.into();
            uta.venue = venue.into();
            uta.rocksdb_path = dir.path().join(id).join("data/persist_manager");
            let targets: BTreeMap<String, TargetPosition> = serde_json::from_value(
                serde_json::json!({"BTCUSDT": {"qty": qty, "signal": 0}, "ETHUSDT": {"qty": "clear", "signal": -1}}),
            )
            .unwrap();
            runtime
                .publish_strategy(&uta, "uta_shared", &parameters, &BTreeMap::new(), &targets)
                .await
                .unwrap();
            let key = format!("{id}:{venue}:batch_exec:uta_shared");
            let raw: String = connection.get(&key).await.unwrap();
            let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(value["targets"]["BTCUSDT"]["qty"], qty);
            assert_eq!(value["targets"]["ETHUSDT"]["qty"], "clear");
            assert_eq!(
                runtime
                    .load_exec_target_snapshot(&uta)
                    .await
                    .unwrap()
                    .aggregate_targets["ETHUSDT"],
                0.0
            );
            for symbol in ["BTC", "BTCUSD", "BTCUSDC"] {
                let wrong = BTreeMap::from([(
                    symbol.into(),
                    TargetPosition {
                        clear: false,
                        qty: 1.0,
                        signal: 0,
                    },
                )]);
                assert!(
                    runtime
                        .publish_strategy(&uta, "uta_shared", &parameters, &BTreeMap::new(), &wrong)
                        .await
                        .is_err()
                );
                assert_eq!(connection.get::<_, String>(&key).await.unwrap(), raw);
            }
        }
        // The proxy only uses fully published rules for its own account.
        let mut proxy_source = source.clone();
        proxy_source.id = "fixture_proxy".into();
        proxy_source.venue = "bybit-futures".into();
        proxy_source.target_proxy = Some(
            toml::from_str(
                r#"
            [symbol_mappings.PEPEUSDT]
            symbol = "1000PEPEUSDT"
            source_contract_multiplier = 1
            target_contract_multiplier = 1000
        "#,
            )
            .unwrap(),
        );
        let incoming: BTreeMap<String, TargetPosition> =
            serde_json::from_value(serde_json::json!({
                "PEPEUSDT":{"qty":2000,"signal":-1}, "BTCUSDT":1,
                "ETHUSDT":"clear", "UNKNOWNUSDT":7, "BTC":2
            }))
            .unwrap();
        assert!(
            runtime
                .project_targets(&proxy_source, &incoming, 3.0)
                .is_err()
        );
        let rules = MarketRulesSnapshot {
            venue: "bybit-futures".into(),
            execution_backend: "native".into(),
            portfolio_id: None,
            fetched_at_us: next_updated_at_us(None),
            symbols: ["BTCUSDT", "ETHUSDT", "1000PEPEUSDT"]
                .into_iter()
                .map(|symbol| {
                    (
                        symbol.into(),
                        crate::market_rules::MarketRule {
                            status: "Trading".into(),
                            base_asset: symbol.strip_suffix("USDT").unwrap().into(),
                            quote_asset: "USDT".into(),
                            price_tick: "0.001".into(),
                            qty_step: "0.001".into(),
                            min_qty: "0.001".into(),
                            min_notional: None,
                            contract_multiplier: None,
                        },
                    )
                })
                .collect(),
        };
        runtime
            .publish_market_rules(&proxy_source, &rules)
            .await
            .unwrap();
        let projection = runtime
            .clone()
            .project_targets(&proxy_source, &incoming, 3.0)
            .unwrap()
            .unwrap();
        assert_eq!(projection.filtered.len(), 2);
        let mut selected = parameters.clone();
        selected.signal_execution_enabled = true;
        selected.single_order_usdt = 123.0;
        let proxy_overrides = projection.remap(&BTreeMap::from([("PEPEUSDT".into(), selected)]));
        runtime
            .publish_strategy(
                &proxy_source,
                "proxy",
                &parameters,
                &proxy_overrides,
                &projection.targets,
            )
            .await
            .unwrap();
        let key = "fixture_proxy:bybit-futures:batch_exec:proxy";
        let raw: String = connection.get(key).await.unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["targets"].as_object().unwrap().len(), 3);
        assert_eq!(value["targets"]["1000PEPEUSDT"]["qty"], 6.0);
        assert_eq!(value["targets"]["1000PEPEUSDT"]["signal"], -1);
        assert_eq!(value["targets"]["ETHUSDT"]["qty"], "clear");
        assert_eq!(
            value["symbol_overrides"]["1000PEPEUSDT"]["single_order_usdt"],
            123.0
        );
        let mut other = proxy_source.clone();
        other.id = "other_proxy".into();
        assert!(runtime.project_targets(&other, &incoming, 3.0).is_err());
        let mut invalid = rules.clone();
        invalid.symbols.clear();
        assert!(
            runtime
                .publish_market_rules(&proxy_source, &invalid)
                .await
                .is_err()
        );
        assert_eq!(
            runtime
                .project_targets(&proxy_source, &incoming, 3.0)
                .unwrap()
                .unwrap(),
            projection
        );
        let unsupported = BTreeMap::from([("UNKNOWNUSDT".into(), incoming["UNKNOWNUSDT"])]);
        let empty = runtime
            .project_targets(&proxy_source, &unsupported, 3.0)
            .unwrap()
            .unwrap();
        runtime
            .publish_strategy(
                &proxy_source,
                "proxy",
                &parameters,
                &BTreeMap::new(),
                &empty.targets,
            )
            .await
            .unwrap();
        let raw: String = connection.get(key).await.unwrap();
        assert!(
            serde_json::from_str::<serde_json::Value>(&raw).unwrap()["targets"]
                .as_object()
                .unwrap()
                .is_empty()
        );

        let bybit_keys: Vec<String> = connection
            .keys("fixture_bybit:bitget-futures:*")
            .await
            .unwrap();
        let bitget_keys: Vec<String> = connection
            .keys("fixture_bitget:bybit-futures:*")
            .await
            .unwrap();
        assert!(bybit_keys.is_empty() && bitget_keys.is_empty());
        let linear_targets = targets
            .iter()
            .filter(|(symbol, _)| symbol.ends_with("USDT") || symbol.ends_with("USDC"))
            .map(|(symbol, target)| (symbol.clone(), *target))
            .collect();
        let coin_targets = BTreeMap::from([("BTCUSD".into(), targets["BTCUSD"])]);
        runtime
            .publish_strategy(
                &source,
                "shared",
                &parameters,
                &BTreeMap::new(),
                &linear_targets,
            )
            .await
            .unwrap();
        runtime
            .publish_strategy(
                &coin_source,
                "shared",
                &parameters,
                &overrides,
                &coin_targets,
            )
            .await
            .unwrap();
        let clear_targets: BTreeMap<String, TargetPosition> =
            serde_json::from_value(serde_json::json!({
            "BTCUSDT":{"qty":"clear","signal":1},"ETHUSDT":{"qty":0.0,"signal":0}}))
            .unwrap();
        runtime
            .publish_strategy(
                &source,
                "recovered",
                &parameters,
                &BTreeMap::new(),
                &clear_targets,
            )
            .await
            .unwrap();
        let clear_raw: String = connection
            .get("fixture_um:binance-futures:batch_exec:recovered")
            .await
            .unwrap();
        let clear_json: serde_json::Value = serde_json::from_str(&clear_raw).unwrap();
        assert_eq!(clear_json["targets"]["BTCUSDT"]["qty"], "clear");
        assert_eq!(clear_json["targets"]["ETHUSDT"]["qty"], 0.0);
        let clear_state =
            decode_exec_strategy_target_state("batch_exec", "recovered", &clear_json).unwrap();
        assert_eq!(clear_state.targets["BTCUSDT"], 0.0);
        let um_key = "fixture_um:binance-futures:batch_exec:shared";
        let cm_key = "fixture_cm:binance-coin-futures:batch_exec:shared";
        let um_raw: String = connection.get(um_key).await.unwrap();
        let cm_raw: String = connection.get(cm_key).await.unwrap();
        let um: serde_json::Value = serde_json::from_str(&um_raw).unwrap();
        let cm: serde_json::Value = serde_json::from_str(&cm_raw).unwrap();
        assert_eq!(um["targets"].as_object().unwrap().len(), 2);
        assert!(um["targets"].get("BTCUSD").is_none());
        assert_eq!(cm["targets"]["BTCUSD"]["qty"], 0.01);
        assert_eq!(cm["symbol_overrides"]["BTCUSD"]["single_order_usdt"], 250.0);
        let snapshot = runtime.load_exec_target_snapshot(&source).await.unwrap();
        assert_eq!(snapshot.strategies.len(), 2);
        assert_eq!(snapshot.aggregate_targets.len(), 3);
        assert_eq!(snapshot.strategies["recovered"].targets["BTCUSDT"], 0.0);
        assert!(!snapshot.aggregate_targets.contains_key("BTCUSD"));
        let coin_snapshot = runtime
            .load_exec_target_snapshot(&coin_source)
            .await
            .unwrap();
        assert_eq!(coin_snapshot.aggregate_targets.len(), 1);
        assert_eq!(coin_snapshot.strategies["shared"].targets["BTCUSD"], 0.01);

        let removed_key = "fixture_cm:binance-coin-futures:batch_exec:removed_strategy_names";
        let _: () = connection.set(removed_key, r#"["shared"]"#).await.unwrap();
        assert!(
            runtime
                .publish_strategy(
                    &coin_source,
                    "shared",
                    &parameters,
                    &overrides,
                    &coin_targets
                )
                .await
                .is_err()
        );
        assert_eq!(connection.get::<_, String>(um_key).await.unwrap(), um_raw);
        assert_eq!(connection.get::<_, String>(cm_key).await.unwrap(), cm_raw);
        let _: () = connection.del(removed_key).await.unwrap();
        parameters.algorithm = ExecutionAlgorithm::Chase;
        runtime
            .publish_strategy(
                &coin_source,
                "shared",
                &parameters,
                &BTreeMap::new(),
                &coin_targets,
            )
            .await
            .unwrap();
        let switch: String = connection
            .get("fixture_cm:binance-coin-futures:exec_switch:shared")
            .await
            .unwrap();
        let switch: serde_json::Value = serde_json::from_str(&switch).unwrap();
        assert_eq!(switch["from_family"], "batch_exec");
        assert_eq!(switch["to_family"], "chase_exec");
        assert_eq!(switch["state"], "requested");
        assert_eq!(
            connection
                .get::<_, Option<String>>("fixture_um:binance-futures:exec_switch:shared")
                .await
                .unwrap(),
            None
        );
        runtime
            .request_strategy_removal(&coin_source, "shared", ExecutionFamily::BatchExec)
            .await
            .unwrap();
        let names: String = connection
            .get("fixture_cm:binance-coin-futures:batch_exec:strategy_names")
            .await
            .unwrap();
        let removed: String = connection.get(removed_key).await.unwrap();
        assert_eq!(names, "[]");
        assert_eq!(removed, r#"["shared"]"#);
        assert_eq!(connection.get::<_, String>(um_key).await.unwrap(), um_raw);
        assert_eq!(
            connection
                .get::<_, String>("fixture_um:binance-futures:batch_exec:strategy_names")
                .await
                .unwrap(),
            r#"["recovered","shared"]"#
        );
        let foreign_keys: Vec<String> = connection
            .keys("fixture_cm:binance-futures:*")
            .await
            .unwrap();
        assert!(foreign_keys.is_empty());

        // Same source/name and same coin, routed atomically to independent
        // cash/perpetual ledgers; omission clears the old cash target.
        for (source_id, venue, backend, cash_venue) in [
            ("fixture_rx", "binance-futures", "rapidx", "binance-margin"),
            (
                "fixture_okx_native",
                "okex-futures",
                "native",
                "okex-margin",
            ),
        ] {
            let mut rx = source.clone();
            rx.id = source_id.into();
            rx.venue = venue.into();
            rx.env_path = Some(dir.path().join("rx.env"));
            std::fs::write(
                rx.env_path.as_ref().unwrap(),
                format!("TRADE_ENGINE_EXEC_BACKEND={backend}\n"),
            )
            .unwrap();
            let mixed = BTreeMap::from([
                (
                    "BTC".into(),
                    TargetPosition {
                        clear: false,
                        qty: 1.0,
                        signal: 1,
                    },
                ),
                (
                    "BTCUSDT".into(),
                    TargetPosition {
                        clear: false,
                        qty: -1.0,
                        signal: -1,
                    },
                ),
            ]);
            let paced = OrderParameters {
                algorithm: ExecutionAlgorithm::PacedTwap,
                twap_minutes: 12,
                ..parameters.clone()
            };
            let result = runtime
                .publish_strategy(&rx, "paced", &paced, &BTreeMap::new(), &mixed)
                .await;
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("cash order template")
            );
            let keys: Vec<String> = connection
                .keys(format!("{source_id}:*:batch_exec:paced"))
                .await
                .unwrap();
            assert!(keys.is_empty());
            let cash_overrides = BTreeMap::from([("BTC".to_string(), valid_parameters())]);
            runtime
                .publish_strategy(&rx, "paced", &paced, &cash_overrides, &mixed)
                .await
                .unwrap();
            for (scope, expected) in [(venue, "paced_twap"), (cash_venue, "batch")] {
                let raw: String = connection
                    .get(format!("{source_id}:{scope}:batch_exec:paced"))
                    .await
                    .unwrap();
                let saved: serde_json::Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(saved["algorithm"], expected);
                assert_eq!(
                    saved["twap_minutes"].as_i64(),
                    (scope == venue).then_some(12)
                );
            }
            for algorithm in [
                ExecutionAlgorithm::Batch,
                ExecutionAlgorithm::Chase,
                ExecutionAlgorithm::Grid,
            ] {
                parameters.algorithm = algorithm;
                let name = algorithm.as_str();
                runtime
                    .publish_strategy(&rx, name, &parameters, &BTreeMap::new(), &mixed)
                    .await
                    .unwrap();
                let prefix = format!(
                    "{source_id}:{cash_venue}:{}:{name}",
                    algorithm.family().redis_namespace()
                );
                let raw: String = connection.get(&prefix).await.unwrap();
                let cash: serde_json::Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(cash["targets"].as_object().unwrap().len(), 1);
                assert_eq!(cash["targets"]["BTC"]["qty"], 1.0);
                let raw: String = connection
                    .get(format!(
                        "{source_id}:{venue}:{}:{name}",
                        algorithm.family().redis_namespace()
                    ))
                    .await
                    .unwrap();
                let swap: serde_json::Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(swap["targets"].as_object().unwrap().len(), 1);
                assert_eq!(swap["targets"]["BTCUSDT"]["qty"], -1.0);
                let snapshot = runtime.load_exec_target_snapshot(&rx).await.unwrap();
                assert_eq!(snapshot.strategies[name].targets["BTC"], 1.0);
                assert_eq!(snapshot.strategies[name].targets["BTCUSDT"], -1.0);
                runtime
                    .publish_strategy(
                        &rx,
                        name,
                        &parameters,
                        &BTreeMap::new(),
                        &BTreeMap::from([("BTCUSDT".into(), mixed["BTCUSDT"])]),
                    )
                    .await
                    .unwrap();
                let raw: String = connection.get(&prefix).await.unwrap();
                assert!(
                    serde_json::from_str::<serde_json::Value>(&raw).unwrap()["targets"]
                        .as_object()
                        .unwrap()
                        .is_empty()
                );
                runtime
                    .request_strategy_removal(&rx, name, algorithm.family())
                    .await
                    .unwrap();
            }
        }
    }

    #[test]
    fn next_version_never_goes_backwards() {
        assert!(next_updated_at_us(None) > 0);
        assert_eq!(next_updated_at_us(Some(i64::MAX)), i64::MAX);
        let current = next_updated_at_us(None);
        assert!(next_updated_at_us(Some(current)) > current);
    }

    #[test]
    fn runtime_target_signal_filter_uses_effective_symbol_order_strategy() {
        let mut defaults = valid_parameters();
        defaults.signal_execution_enabled = false;
        let mut passthrough = defaults.clone();
        passthrough.signal_execution_enabled = true;
        let symbol_order_parameters = BTreeMap::from([
            ("ETHUSDT".to_string(), passthrough),
            ("SOLUSDT".to_string(), defaults.clone()),
        ]);
        let targets = BTreeMap::from([
            (
                "BTCUSDT".to_string(),
                TargetPosition {
                    clear: false,
                    qty: 0.1,
                    signal: 1,
                },
            ),
            (
                "ETHUSDT".to_string(),
                TargetPosition {
                    clear: false,
                    qty: -2.0,
                    signal: -1,
                },
            ),
            (
                "SOLUSDT".to_string(),
                TargetPosition {
                    clear: false,
                    qty: 3.0,
                    signal: 2,
                },
            ),
        ]);

        let filtered = filter_runtime_target_signals(&defaults, &symbol_order_parameters, &targets);

        assert_eq!(filtered["BTCUSDT"].qty, 0.1);
        assert_eq!(filtered["BTCUSDT"].signal, 0);
        assert_eq!(filtered["ETHUSDT"].signal, -1);
        assert_eq!(filtered["SOLUSDT"].signal, 0);
        assert_eq!(targets["BTCUSDT"].signal, 1);
    }

    #[test]
    fn exec_order_rate_limit_contract_uses_account_risk_hash() {
        let mut source = SourceConfig {
            id: "binance_exec_trade01".to_string(),
            account: "trade01".to_string(),
            alias: None,
            venue: "binance-futures".to_string(),
            rocksdb_path: "/tmp/orders".into(),
            enabled: true,
            monitor_enabled: true,
            estimated_fee_rate: Some(0.0),
            maker_fee_rate: Some(0.0),
            taker_fee_rate: Some(0.0),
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
        assert_eq!(
            exec_risk_params_key(&source),
            "binance_exec_trade01:binance-futures:pre_trade_risk_params"
        );
        assert_eq!(default_exec_order_rate_limits(&source), Some((1_200, 300)));
        for venue in [
            "binance-coin-futures",
            "binance-margin",
            "okex-futures",
            "bybit-futures",
            "bitget-futures",
        ] {
            source.venue = venue.into();
            assert_eq!(default_exec_order_rate_limits(&source), None);
        }
        assert_eq!(parse_exec_order_rate_limit(None, "limit").unwrap(), 0);
        assert_eq!(
            parse_exec_order_rate_limit(Some("400"), "limit").unwrap(),
            400
        );
        assert!(parse_exec_order_rate_limit(Some("-1"), "limit").is_err());
        assert!(parse_exec_order_rate_limit(Some("bad"), "limit").is_err());
    }

    #[test]
    fn decode_strategy_names_sorts_and_rejects_duplicates() {
        let names =
            decode_strategy_names(Some(r#"["CTA_B","CTA_A"]"#.to_string()), "strategy index")
                .unwrap();
        assert_eq!(names, vec!["CTA_A".to_string(), "CTA_B".to_string()]);
        let system_names = decode_strategy_names(
            Some(r#"["SYSTEM_BNB_RESERVE","CTA_A"]"#.into()),
            "strategy index",
        )
        .unwrap();
        assert_eq!(system_names, vec!["CTA_A", "SYSTEM_BNB_RESERVE"]);
        assert!(
            decode_strategy_names(Some(r#"["CTA_A","CTA_A"]"#.to_string()), "strategy index")
                .is_err()
        );
    }

    #[test]
    fn redis_payload_omits_empty_overrides_and_preserves_symbol_overrides() {
        let mut parameters = valid_parameters();
        let targets = BTreeMap::new();
        let empty = BTreeMap::new();
        let without_overrides = serde_json::to_value(StoredBatchExecConfig {
            algorithm: parameters.algorithm,
            pov: &parameters.pov,
            grid: (parameters.algorithm == ExecutionAlgorithm::Grid).then_some(&parameters.grid),
            twap_minutes: (parameters.algorithm == ExecutionAlgorithm::PacedTwap)
                .then_some(parameters.twap_minutes),
            single_order_usdt: parameters.single_order_usdt,
            orders_per_batch: parameters.orders_per_batch,
            max_batch: parameters.max_batch,
            maker_price_anchor: &parameters.maker_price_anchor,
            tick_spacing: parameters.tick_spacing,
            batch_interval_ms: parameters.batch_interval_ms,
            maker_timeout_ms: parameters.maker_timeout_ms,
            max_maker_requotes: parameters.max_maker_requotes,
            target_tolerance_usdt: parameters.target_tolerance_usdt,
            symbol_overrides: &empty,
            targets: &targets,
            updated_at_us: 1,
        })
        .unwrap();
        assert!(without_overrides.get("grid").is_none());
        assert!(without_overrides.get("symbol_overrides").is_none());
        assert!(without_overrides.get("signal_execution_enabled").is_none());

        let overrides = BTreeMap::from([(
            "BTCUSDT".to_string(),
            OrderParameterOverrides {
                single_order_usdt: Some(250.0),
                ..Default::default()
            },
        )]);
        parameters.algorithm = ExecutionAlgorithm::Grid;
        parameters.grid.spot.orders_per_batch = 2;
        parameters.grid.futures.orders_per_batch = 5;
        parameters.grid.futures.maker_timeout_ms = 9000;
        parameters.grid.spot.vol_multiplier = 0.5;
        parameters.grid.spot.max_maker_requotes = None;
        parameters.grid.futures.vol_multiplier = 2.0;
        parameters.grid.futures.max_maker_requotes = Some(4);
        let with_overrides = serde_json::to_value(StoredBatchExecConfig {
            algorithm: parameters.algorithm,
            pov: &parameters.pov,
            grid: (parameters.algorithm == ExecutionAlgorithm::Grid).then_some(&parameters.grid),
            twap_minutes: (parameters.algorithm == ExecutionAlgorithm::PacedTwap)
                .then_some(parameters.twap_minutes),
            single_order_usdt: parameters.single_order_usdt,
            orders_per_batch: parameters.orders_per_batch,
            max_batch: parameters.max_batch,
            maker_price_anchor: &parameters.maker_price_anchor,
            tick_spacing: parameters.tick_spacing,
            batch_interval_ms: parameters.batch_interval_ms,
            maker_timeout_ms: parameters.maker_timeout_ms,
            max_maker_requotes: parameters.max_maker_requotes,
            target_tolerance_usdt: parameters.target_tolerance_usdt,
            symbol_overrides: &overrides,
            targets: &targets,
            updated_at_us: 1,
        })
        .unwrap();
        assert_eq!(with_overrides["grid"]["spot"]["orders_per_batch"], 2);
        assert_eq!(with_overrides["grid"]["futures"]["orders_per_batch"], 5);
        assert_eq!(with_overrides["grid"]["futures"]["maker_timeout_ms"], 9000);
        assert_eq!(with_overrides["grid"]["futures"]["max_maker_requotes"], 4);
        assert!(with_overrides["grid"]["spot"]["max_maker_requotes"].is_null());
        assert_eq!(with_overrides["grid"]["spot"]["vol_multiplier"], 0.5);
        assert_eq!(with_overrides["grid"]["futures"]["vol_multiplier"], 2.0);
        assert!(with_overrides["grid"].get("open_buy_vol_scale").is_none());
        assert_eq!(
            with_overrides["symbol_overrides"]["BTCUSDT"]["single_order_usdt"],
            250.0
        );
    }

    #[test]
    fn chase_payload_matches_exec_contract() {
        let mut parameters = valid_parameters();
        parameters.algorithm = ExecutionAlgorithm::Chase;
        parameters.chase.max_batch = 8;
        parameters.chase.max_open_batches = 3;
        let targets = BTreeMap::from([(
            "BTCUSDT".to_string(),
            TargetPosition {
                clear: false,
                qty: 0.1,
                signal: 0,
            },
        )]);
        let overrides = BTreeMap::from([(
            "BTCUSDT".to_string(),
            ChaseParameterOverrides {
                maker_recenter_trigger_bps: Some(0.0),
                ..Default::default()
            },
        )]);
        let payload = serde_json::to_value(StoredChaseExecConfig {
            batch_floor_usdt: parameters.chase.batch_floor_usdt,
            max_batch: parameters.chase.max_batch,
            max_open_batches: parameters.chase.max_open_batches,
            maker_recenter_trigger_bps: parameters.chase.maker_recenter_trigger_bps,
            maker_amend_cooldown_ms: parameters.chase.maker_amend_cooldown_ms,
            maker_timeout_sec: parameters.chase.maker_timeout_sec,
            target_tolerance_usdt: parameters.chase.target_tolerance_usdt,
            strategy_order_rate_limit_per_min: parameters.chase.strategy_order_rate_limit_per_min,
            strategy_order_rate_limit_10s: parameters.chase.strategy_order_rate_limit_10s,
            symbol_overrides: &overrides,
            targets: &targets,
            updated_at_us: 1,
        })
        .unwrap();
        assert_eq!(payload["max_batch"], 8);
        assert_eq!(payload["max_open_batches"], 3);
        assert_eq!(payload["strategy_order_rate_limit_per_min"], 0);
        assert_eq!(payload["strategy_order_rate_limit_10s"], 0);
        assert_eq!(
            payload["symbol_overrides"]["BTCUSDT"]["maker_recenter_trigger_bps"],
            0.0
        );
        assert!(payload.get("algorithm").is_none());
        assert!(payload.get("maker_price_anchor").is_none());
        assert!(payload.get("signal_execution_enabled").is_none());
    }

    #[test]
    fn monitor_target_state_decodes_structured_and_legacy_targets() {
        let stored = serde_json::json!({
            "updated_at_us": 123_456,
            "targets": {
                "BTCUSDT": {"qty": 0.25, "signal": 1},
                "ETHUSDT": -2.0
            }
        });
        let decoded = decode_exec_strategy_target_state("batch_exec", "cta_a", &stored).unwrap();
        assert_eq!(decoded.family, "batch_exec");
        assert_eq!(decoded.updated_at_us, 123_456);
        assert_eq!(decoded.targets["BTCUSDT"], 0.25);
        assert_eq!(decoded.targets["ETHUSDT"], -2.0);
    }

    #[test]
    fn monitor_target_state_requires_a_publish_version() {
        let stored = serde_json::json!({
            "targets": {"BTCUSDT": {"qty": 0.25, "signal": 0}}
        });
        let error = decode_exec_strategy_target_state("batch_exec", "cta_a", &stored)
            .expect_err("missing updated_at_us must make application verification fail");
        assert!(error.to_string().contains("updated_at_us"));
    }
}

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionAlgorithm {
    #[default]
    Batch,
    Pov,
    Chase,
    Ctaker,
    PacedTwap,
    Grid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionFamily {
    BatchExec,
    ChaseExec,
}

impl ExecutionAlgorithm {
    pub const fn is_experimental(self) -> bool {
        matches!(self, Self::Pov | Self::Chase)
    }

    pub const fn family(self) -> ExecutionFamily {
        match self {
            Self::Batch | Self::Pov | Self::Ctaker | Self::Grid | Self::PacedTwap => {
                ExecutionFamily::BatchExec
            }
            Self::Chase => ExecutionFamily::ChaseExec,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Batch => "batch",
            Self::Pov => "pov",
            Self::Chase => "chase",
            Self::Ctaker => "ctaker",
            Self::PacedTwap => "paced_twap",
            Self::Grid => "grid",
        }
    }
}

impl ExecutionFamily {
    pub const fn redis_namespace(self) -> &'static str {
        match self {
            Self::BatchExec => "batch_exec",
            Self::ChaseExec => "chase_exec",
        }
    }

    pub const fn config_api_name(self) -> &'static str {
        self.redis_namespace()
    }

    pub const fn opposite(self) -> Self {
        match self {
            Self::BatchExec => Self::ChaseExec,
            Self::ChaseExec => Self::BatchExec,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GridParameters {
    pub spot: GridSpotParameters,
    pub futures: GridFuturesParameters,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GridSpotParameters {
    pub orders_per_batch: u32,
    pub maker_timeout_ms: u32,
    pub vol_multiplier: f64,
    /// Additional maker rounds after the first; None means unlimited.
    pub max_maker_requotes: Option<u32>,
}

impl Default for GridSpotParameters {
    fn default() -> Self {
        Self {
            orders_per_batch: 3,
            maker_timeout_ms: 1_000,
            vol_multiplier: 1.0,
            max_maker_requotes: Some(2),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GridFuturesParameters {
    pub orders_per_batch: u32,
    pub maker_timeout_ms: u32,
    pub vol_multiplier: f64,
    pub max_maker_requotes: Option<u32>,
}

impl Default for GridFuturesParameters {
    fn default() -> Self {
        Self {
            orders_per_batch: 3,
            maker_timeout_ms: 1_000,
            vol_multiplier: 1.0,
            max_maker_requotes: None,
        }
    }
}

impl GridParameters {
    pub fn validate(&self) -> std::result::Result<(), String> {
        for (market, count, timeout, multiplier, requotes) in [
            (
                "spot",
                self.spot.orders_per_batch,
                self.spot.maker_timeout_ms,
                self.spot.vol_multiplier,
                self.spot.max_maker_requotes,
            ),
            (
                "futures",
                self.futures.orders_per_batch,
                self.futures.maker_timeout_ms,
                self.futures.vol_multiplier,
                self.futures.max_maker_requotes,
            ),
        ] {
            if count == 0 || timeout == 0 {
                return Err(format!(
                    "grid.{market} split count and maker duration must be positive"
                ));
            }
            if !multiplier.is_finite() || multiplier <= 0.0 {
                return Err(format!(
                    "grid.{market}.vol_multiplier must be finite and positive"
                ));
            }
            if requotes == Some(u32::MAX) {
                return Err(format!(
                    "grid.{market}.max_maker_requotes must be less than uint32 max; use null for unlimited"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PovParameters {
    pub participation_rate: f64,
    pub max_batch_usdt: f64,
    pub max_carry_usdt: f64,
    pub volume_stale_ms: u32,
    pub quote_stale_ms: u32,
    pub duration_ms: u32,
    pub liquidity: String,
    pub limit_price: Option<f64>,
}

impl Default for PovParameters {
    fn default() -> Self {
        Self {
            participation_rate: 0.1,
            max_batch_usdt: 300.0,
            max_carry_usdt: 600.0,
            volume_stale_ms: 5_000,
            quote_stale_ms: 1_000,
            duration_ms: 3_600_000,
            liquidity: "maker_then_taker".to_string(),
            limit_price: None,
        }
    }
}

impl PovParameters {
    pub fn validate(&self) -> std::result::Result<(), String> {
        if !self.participation_rate.is_finite()
            || self.participation_rate <= 0.0
            || self.participation_rate > 1.0
        {
            return Err("pov.participation_rate must be in (0, 1]".to_string());
        }
        if !self.max_batch_usdt.is_finite() || self.max_batch_usdt <= 0.0 {
            return Err("pov.max_batch_usdt must be finite and greater than zero".to_string());
        }
        if !self.max_carry_usdt.is_finite() || self.max_carry_usdt <= 0.0 {
            return Err("pov.max_carry_usdt must be finite and greater than zero".to_string());
        }
        if self.max_carry_usdt < self.max_batch_usdt {
            return Err("pov.max_carry_usdt must be at least max_batch_usdt".to_string());
        }
        if self.volume_stale_ms == 0 || self.quote_stale_ms == 0 || self.duration_ms == 0 {
            return Err("pov timeouts and duration must be greater than zero".to_string());
        }
        if !matches!(
            self.liquidity.as_str(),
            "maker_only" | "taker_only" | "maker_then_taker"
        ) {
            return Err("pov.liquidity is invalid".to_string());
        }
        if self
            .limit_price
            .is_some_and(|price| !price.is_finite() || price <= 0.0)
        {
            return Err("pov.limit_price must be finite and greater than zero".to_string());
        }
        if self.limit_price.is_some() && self.liquidity != "maker_only" {
            return Err("pov.limit_price requires maker_only liquidity".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChaseParameters {
    pub batch_floor_usdt: f64,
    pub max_batch: u32,
    pub max_open_batches: u32,
    pub maker_recenter_trigger_bps: f64,
    pub maker_amend_cooldown_ms: u32,
    pub maker_timeout_sec: u32,
    pub target_tolerance_usdt: f64,
    pub strategy_order_rate_limit_per_min: u32,
    pub strategy_order_rate_limit_10s: u32,
}

impl Default for ChaseParameters {
    fn default() -> Self {
        Self {
            batch_floor_usdt: 100.0,
            max_batch: 4,
            max_open_batches: 2,
            maker_recenter_trigger_bps: 5.0,
            maker_amend_cooldown_ms: 1_000,
            maker_timeout_sec: 120,
            target_tolerance_usdt: 10.0,
            strategy_order_rate_limit_per_min: 0,
            strategy_order_rate_limit_10s: 0,
        }
    }
}

impl ChaseParameters {
    pub fn validate(&self) -> std::result::Result<(), String> {
        if !self.batch_floor_usdt.is_finite() || self.batch_floor_usdt <= 0.0 {
            return Err("chase.batch_floor_usdt must be finite and greater than zero".to_string());
        }
        if self.max_batch == 0 {
            return Err("chase.max_batch must be greater than zero".to_string());
        }
        if self.max_open_batches == 0 || self.max_open_batches > self.max_batch {
            return Err("chase.max_open_batches must be in the range 1..=max_batch".to_string());
        }
        if !self.maker_recenter_trigger_bps.is_finite() || self.maker_recenter_trigger_bps < 0.0 {
            return Err(
                "chase.maker_recenter_trigger_bps must be finite and nonnegative".to_string(),
            );
        }
        if self.maker_timeout_sec == 0 {
            return Err("chase.maker_timeout_sec must be greater than zero".to_string());
        }
        if !self.target_tolerance_usdt.is_finite() || self.target_tolerance_usdt < 0.0 {
            return Err("chase.target_tolerance_usdt must be finite and nonnegative".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderParameters {
    #[serde(default)]
    pub algorithm: ExecutionAlgorithm,
    #[serde(default = "default_twap_minutes")]
    pub twap_minutes: i32,
    #[serde(default)]
    pub pov: PovParameters,
    #[serde(default)]
    pub grid: GridParameters,
    #[serde(default)]
    pub chase: ChaseParameters,
    #[serde(default = "default_signal_execution_enabled")]
    pub signal_execution_enabled: bool,
    pub single_order_usdt: f64,
    pub orders_per_batch: u32,
    #[serde(default = "default_max_batch")]
    pub max_batch: u32,
    pub maker_price_anchor: String,
    pub tick_spacing: u32,
    pub batch_interval_ms: u32,
    pub maker_timeout_ms: u32,
    pub max_maker_requotes: u32,
    pub target_tolerance_usdt: f64,
}

impl Default for OrderParameters {
    fn default() -> Self {
        Self {
            algorithm: ExecutionAlgorithm::Batch,
            twap_minutes: default_twap_minutes(),
            pov: PovParameters::default(),
            grid: GridParameters::default(),
            chase: ChaseParameters::default(),
            signal_execution_enabled: default_signal_execution_enabled(),
            single_order_usdt: 100.0,
            orders_per_batch: 3,
            max_batch: default_max_batch(),
            maker_price_anchor: "own_best".to_string(),
            tick_spacing: 1,
            batch_interval_ms: 500,
            maker_timeout_ms: 1_000,
            max_maker_requotes: 2,
            target_tolerance_usdt: 10.0,
        }
    }
}

impl OrderParameters {
    pub fn validate(&self) -> std::result::Result<(), String> {
        if self.twap_minutes <= 0 {
            return Err("twap_minutes must be a positive integer".into());
        }
        if self.algorithm == ExecutionAlgorithm::Chase {
            return self.chase.validate();
        }
        if !self.single_order_usdt.is_finite() || self.single_order_usdt <= 0.0 {
            return Err("single_order_usdt must be finite and greater than zero".to_string());
        }
        if self.orders_per_batch == 0 {
            return Err("orders_per_batch must be greater than zero".to_string());
        }
        if self.max_batch == 0 {
            return Err("max_batch must be greater than zero".to_string());
        }
        if !matches!(
            self.maker_price_anchor.as_str(),
            "own_best" | "opposite_best_plus_one_tick"
        ) {
            return Err("maker_price_anchor is invalid".to_string());
        }
        if self.maker_timeout_ms == 0 {
            return Err("maker_timeout_ms must be greater than zero".to_string());
        }
        if !self.target_tolerance_usdt.is_finite() || self.target_tolerance_usdt < 0.0 {
            return Err("target_tolerance_usdt must be finite and nonnegative".to_string());
        }
        if self.algorithm == ExecutionAlgorithm::Pov {
            self.pov.validate()?;
        }
        self.grid.validate()?;
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderParameterOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub algorithm: Option<ExecutionAlgorithm>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub twap_minutes: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pov: Option<PovParameters>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grid: Option<GridParameters>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub single_order_usdt: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orders_per_batch: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_batch: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_price_anchor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tick_spacing: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_interval_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_timeout_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_maker_requotes: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_tolerance_usdt: Option<f64>,
}

impl OrderParameterOverrides {
    pub fn is_empty(&self) -> bool {
        self.algorithm.is_none()
            && self.twap_minutes.is_none()
            && self.pov.is_none()
            && self.grid.is_none()
            && self.single_order_usdt.is_none()
            && self.orders_per_batch.is_none()
            && self.max_batch.is_none()
            && self.maker_price_anchor.is_none()
            && self.tick_spacing.is_none()
            && self.batch_interval_ms.is_none()
            && self.maker_timeout_ms.is_none()
            && self.max_maker_requotes.is_none()
            && self.target_tolerance_usdt.is_none()
    }

    pub fn apply_to(&self, defaults: &OrderParameters) -> OrderParameters {
        OrderParameters {
            signal_execution_enabled: defaults.signal_execution_enabled,
            algorithm: self.algorithm.unwrap_or(defaults.algorithm),
            twap_minutes: self.twap_minutes.unwrap_or(defaults.twap_minutes),
            pov: self.pov.clone().unwrap_or_else(|| defaults.pov.clone()),
            grid: self.grid.clone().unwrap_or_else(|| defaults.grid.clone()),
            chase: defaults.chase.clone(),
            single_order_usdt: self.single_order_usdt.unwrap_or(defaults.single_order_usdt),
            orders_per_batch: self.orders_per_batch.unwrap_or(defaults.orders_per_batch),
            max_batch: self.max_batch.unwrap_or(defaults.max_batch),
            maker_price_anchor: self
                .maker_price_anchor
                .clone()
                .unwrap_or_else(|| defaults.maker_price_anchor.clone()),
            tick_spacing: self.tick_spacing.unwrap_or(defaults.tick_spacing),
            batch_interval_ms: self.batch_interval_ms.unwrap_or(defaults.batch_interval_ms),
            maker_timeout_ms: self.maker_timeout_ms.unwrap_or(defaults.maker_timeout_ms),
            max_maker_requotes: self
                .max_maker_requotes
                .unwrap_or(defaults.max_maker_requotes),
            target_tolerance_usdt: self
                .target_tolerance_usdt
                .unwrap_or(defaults.target_tolerance_usdt),
        }
    }

    pub fn from_templates(defaults: &OrderParameters, selected: &OrderParameters) -> Self {
        Self {
            algorithm: (selected.algorithm != defaults.algorithm).then_some(selected.algorithm),
            twap_minutes: (selected.algorithm == ExecutionAlgorithm::PacedTwap
                && (defaults.algorithm != selected.algorithm
                    || defaults.twap_minutes != selected.twap_minutes))
                .then_some(selected.twap_minutes),
            pov: (selected.pov != defaults.pov).then(|| selected.pov.clone()),
            grid: (selected.algorithm == ExecutionAlgorithm::Grid
                && (defaults.algorithm != ExecutionAlgorithm::Grid
                    || selected.grid != defaults.grid))
                .then(|| selected.grid.clone()),
            single_order_usdt: (selected.single_order_usdt != defaults.single_order_usdt)
                .then_some(selected.single_order_usdt),
            orders_per_batch: (selected.orders_per_batch != defaults.orders_per_batch)
                .then_some(selected.orders_per_batch),
            max_batch: (selected.max_batch != defaults.max_batch).then_some(selected.max_batch),
            maker_price_anchor: (selected.maker_price_anchor != defaults.maker_price_anchor)
                .then(|| selected.maker_price_anchor.clone()),
            tick_spacing: (selected.tick_spacing != defaults.tick_spacing)
                .then_some(selected.tick_spacing),
            batch_interval_ms: (selected.batch_interval_ms != defaults.batch_interval_ms)
                .then_some(selected.batch_interval_ms),
            maker_timeout_ms: (selected.maker_timeout_ms != defaults.maker_timeout_ms)
                .then_some(selected.maker_timeout_ms),
            max_maker_requotes: (selected.max_maker_requotes != defaults.max_maker_requotes)
                .then_some(selected.max_maker_requotes),
            target_tolerance_usdt: (selected.target_tolerance_usdt
                != defaults.target_tolerance_usdt)
                .then_some(selected.target_tolerance_usdt),
        }
    }

    pub fn validate(&self) -> std::result::Result<(), String> {
        let selected = self.apply_to(&OrderParameters::default());
        if selected.algorithm.family() != ExecutionFamily::BatchExec {
            return Err("batch_exec symbol override cannot select chase".to_string());
        }
        selected.validate()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChaseParameterOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_floor_usdt: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_batch: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_open_batches: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_recenter_trigger_bps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_amend_cooldown_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_timeout_sec: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_tolerance_usdt: Option<f64>,
}

impl ChaseParameterOverrides {
    pub fn is_empty(&self) -> bool {
        self.batch_floor_usdt.is_none()
            && self.max_batch.is_none()
            && self.max_open_batches.is_none()
            && self.maker_recenter_trigger_bps.is_none()
            && self.maker_amend_cooldown_ms.is_none()
            && self.maker_timeout_sec.is_none()
            && self.target_tolerance_usdt.is_none()
    }

    pub fn from_templates(defaults: &ChaseParameters, selected: &ChaseParameters) -> Self {
        Self {
            batch_floor_usdt: (selected.batch_floor_usdt != defaults.batch_floor_usdt)
                .then_some(selected.batch_floor_usdt),
            max_batch: (selected.max_batch != defaults.max_batch).then_some(selected.max_batch),
            max_open_batches: (selected.max_open_batches != defaults.max_open_batches)
                .then_some(selected.max_open_batches),
            maker_recenter_trigger_bps: (selected.maker_recenter_trigger_bps
                != defaults.maker_recenter_trigger_bps)
                .then_some(selected.maker_recenter_trigger_bps),
            maker_amend_cooldown_ms: (selected.maker_amend_cooldown_ms
                != defaults.maker_amend_cooldown_ms)
                .then_some(selected.maker_amend_cooldown_ms),
            maker_timeout_sec: (selected.maker_timeout_sec != defaults.maker_timeout_sec)
                .then_some(selected.maker_timeout_sec),
            target_tolerance_usdt: (selected.target_tolerance_usdt
                != defaults.target_tolerance_usdt)
                .then_some(selected.target_tolerance_usdt),
        }
    }
}

pub fn validate_exec_symbol(symbol: &str) -> std::result::Result<(), String> {
    let is_delivery = symbol.len() > 9
        && symbol.as_bytes()[symbol.len() - 6..]
            .iter()
            .all(u8::is_ascii_digit)
        && symbol
            .get(..symbol.len() - 6)
            .is_some_and(|root| root.ends_with("USD"));
    if is_delivery {
        return Err(format!("only perpetual contracts are supported: {symbol}"));
    }
    if symbol.is_empty()
        || !symbol.chars().all(|ch| {
            if ch.is_ascii() {
                ch.is_ascii_uppercase() || ch.is_ascii_digit()
            } else {
                ch.is_alphanumeric()
            }
        })
    {
        return Err(format!("invalid symbol: {symbol}"));
    }
    Ok(())
}

/// Perpetual targets use USD / USDC / USDT; Binance's PERP suffix is wire-only.
pub fn normalize_exec_symbol(raw: &str) -> std::result::Result<String, String> {
    let symbol = raw.trim().to_uppercase();
    let symbol = if let Some((root, suffix)) = symbol.split_once('_') {
        if root.len() > 3
            && root.ends_with("USD")
            && root.bytes().all(|ch| ch.is_ascii_alphanumeric())
            && suffix == "PERP"
        {
            root.to_string()
        } else {
            return Err(format!("invalid symbol: {raw}"));
        }
    } else {
        symbol
    };
    let symbol = if symbol.ends_with("USDPERP") {
        symbol[..symbol.len() - "PERP".len()].to_string()
    } else {
        symbol
    };
    validate_exec_symbol(&symbol)?;
    Ok(symbol)
}

pub fn binance_coin_wire_symbol(symbol: &str) -> std::result::Result<String, String> {
    let symbol = normalize_exec_symbol(symbol)?;
    if !symbol.ends_with("USD")
        || symbol.len() <= 3
        || !symbol.bytes().all(|ch| ch.is_ascii_alphanumeric())
    {
        return Err(format!(
            "COIN-M perpetual symbol must end with USD, e.g. BTCUSD: {symbol}"
        ));
    }
    Ok(format!("{symbol}_PERP"))
}

pub fn normalize_symbol_map<T>(
    values: BTreeMap<String, T>,
) -> std::result::Result<BTreeMap<String, T>, String> {
    let mut normalized = BTreeMap::new();
    for (raw, value) in values {
        let symbol = normalize_exec_symbol(&raw)?;
        if normalized.insert(symbol.clone(), value).is_some() {
            return Err(format!("duplicate normalized symbol: {symbol}"));
        }
    }
    Ok(normalized)
}

pub fn validate_symbol_order_parameter_overrides(
    overrides: &BTreeMap<String, OrderParameterOverrides>,
) -> std::result::Result<(), String> {
    for (symbol, override_parameters) in overrides {
        if validate_exec_symbol(symbol).is_err() {
            return Err(format!("invalid symbol override: {symbol}"));
        }
        if override_parameters.is_empty() {
            return Err(format!(
                "symbol_overrides.{symbol} must override at least one parameter"
            ));
        }
        override_parameters
            .validate()
            .map_err(|error| format!("symbol_overrides.{symbol}.{error}"))?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct OrderStrategyView {
    pub source_id: String,
    pub strategy_name: String,
    pub order_parameters: OrderParameters,
    pub symbol_overrides: BTreeMap<String, serde_json::Value>,
    pub updated_at_us: Option<i64>,
    pub target_count: usize,
    pub nonzero_target_count: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveOrderParametersRequest {
    pub strategy_name: String,
    pub expected_updated_at_us: Option<i64>,
    pub order_parameters: OrderParameters,
}

#[derive(Debug, Deserialize)]
struct StrategyIndexResponse {
    strategies: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct StrategyResponse {
    strategy_name: String,
    exists: bool,
    config: serde_json::Value,
}

pub const ALLOWED_TARGET_SIGNALS: [i32; 5] = [-2, -1, 0, 1, 2];

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TargetPosition {
    /// Explicit close-to-zero instruction; numeric zero keeps ordinary tolerance.
    pub clear: bool,
    pub qty: f64,
    pub signal: i32,
}

impl TargetPosition {
    pub fn new(qty: f64, signal: i32) -> std::result::Result<Self, String> {
        if !qty.is_finite() {
            return Err("qty must be finite".to_string());
        }
        validate_target_signal(signal)?;
        Ok(Self {
            qty,
            signal,
            clear: false,
        })
    }
}

impl Serialize for TargetPosition {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        if self.clear && self.qty != 0.0 {
            return Err(serde::ser::Error::custom(
                "clear target must have zero numeric quantity",
            ));
        }
        let mut result = serializer.serialize_struct("TargetPosition", 2)?;
        if self.clear {
            result.serialize_field("qty", "clear")?;
        } else {
            result.serialize_field("qty", &self.qty)?;
        }
        result.serialize_field("signal", &self.signal)?;
        result.end()
    }
}

impl<'de> Deserialize<'de> for TargetPosition {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Quantity {
            Number(f64),
            Command(String),
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum TargetPositionDe {
            Qty(Quantity),
            Object(TargetPositionObject),
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct TargetPositionObject {
            qty: Quantity,
            #[serde(default)]
            signal: Option<i32>,
        }
        let (qty, signal) = match TargetPositionDe::deserialize(deserializer)? {
            TargetPositionDe::Qty(qty) => (qty, 0),
            TargetPositionDe::Object(value) => (value.qty, value.signal.unwrap_or(0)),
        };
        match qty {
            Quantity::Number(qty) => Self::new(qty, signal).map_err(serde::de::Error::custom),
            Quantity::Command(command) if command == "clear" => {
                let mut target = Self::new(0.0, signal).map_err(serde::de::Error::custom)?;
                target.clear = true;
                Ok(target)
            }
            Quantity::Command(_) => Err(serde::de::Error::custom("qty must be a number or clear")),
        }
    }
}

pub fn validate_target_signal(signal: i32) -> std::result::Result<(), String> {
    if ALLOWED_TARGET_SIGNALS.contains(&signal) {
        Ok(())
    } else {
        Err(format!(
            "signal must be one of {}",
            ALLOWED_TARGET_SIGNALS
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

#[derive(Debug, Deserialize)]
struct ExecConfigPayload {
    #[serde(default)]
    algorithm: ExecutionAlgorithm,
    #[serde(default = "default_twap_minutes")]
    twap_minutes: i32,
    #[serde(default)]
    pov: PovParameters,
    #[serde(default)]
    grid: GridParameters,
    single_order_usdt: f64,
    orders_per_batch: u32,
    #[serde(default = "default_max_batch")]
    max_batch: u32,
    maker_price_anchor: String,
    tick_spacing: u32,
    batch_interval_ms: u32,
    maker_timeout_ms: u32,
    max_maker_requotes: u32,
    target_tolerance_usdt: f64,
    #[serde(default)]
    targets: BTreeMap<String, TargetPosition>,
    #[serde(default)]
    symbol_overrides: BTreeMap<String, OrderParameterOverrides>,
    updated_at_us: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChaseExecConfigPayload {
    batch_floor_usdt: f64,
    max_batch: u32,
    max_open_batches: u32,
    maker_recenter_trigger_bps: f64,
    maker_amend_cooldown_ms: u32,
    maker_timeout_sec: u32,
    target_tolerance_usdt: f64,
    #[serde(default)]
    strategy_order_rate_limit_per_min: u32,
    #[serde(default)]
    strategy_order_rate_limit_10s: u32,
    #[serde(default)]
    targets: BTreeMap<String, TargetPosition>,
    #[serde(default)]
    symbol_overrides: BTreeMap<String, serde_json::Value>,
    updated_at_us: Option<i64>,
}

impl ChaseExecConfigPayload {
    fn order_parameters(&self) -> ChaseParameters {
        ChaseParameters {
            batch_floor_usdt: self.batch_floor_usdt,
            max_batch: self.max_batch,
            max_open_batches: self.max_open_batches,
            maker_recenter_trigger_bps: self.maker_recenter_trigger_bps,
            maker_amend_cooldown_ms: self.maker_amend_cooldown_ms,
            maker_timeout_sec: self.maker_timeout_sec,
            target_tolerance_usdt: self.target_tolerance_usdt,
            strategy_order_rate_limit_per_min: self.strategy_order_rate_limit_per_min,
            strategy_order_rate_limit_10s: self.strategy_order_rate_limit_10s,
        }
    }
}

impl ExecConfigPayload {
    fn order_parameters(&self) -> OrderParameters {
        OrderParameters {
            algorithm: self.algorithm,
            twap_minutes: self.twap_minutes,
            pov: self.pov.clone(),
            grid: self.grid.clone(),
            chase: ChaseParameters::default(),
            signal_execution_enabled: default_signal_execution_enabled(),
            single_order_usdt: self.single_order_usdt,
            orders_per_batch: self.orders_per_batch,
            max_batch: self.max_batch,
            maker_price_anchor: self.maker_price_anchor.clone(),
            tick_spacing: self.tick_spacing,
            batch_interval_ms: self.batch_interval_ms,
            maker_timeout_ms: self.maker_timeout_ms,
            max_maker_requotes: self.max_maker_requotes,
            target_tolerance_usdt: self.target_tolerance_usdt,
        }
    }
}

const fn default_twap_minutes() -> i32 {
    5
}

const fn default_max_batch() -> u32 {
    20
}

const fn default_signal_execution_enabled() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct SaveResponse {
    strategy_name: String,
    order_parameters: serde_json::Value,
    #[serde(default)]
    symbol_overrides: BTreeMap<String, serde_json::Value>,
    updated_at_us: i64,
}

#[derive(Debug, Deserialize)]
struct UpstreamErrorResponse {
    error: Option<String>,
}

#[derive(Serialize)]
struct UpstreamSaveRequest<'a> {
    strategy_name: &'a str,
    execution_family: &'a str,
    expected_updated_at_us: Option<i64>,
    order_parameters: serde_json::Value,
}

#[derive(Debug)]
pub struct ExecConfigError {
    status: Option<StatusCode>,
    message: String,
}

impl ExecConfigError {
    pub fn status(&self) -> Option<StatusCode> {
        self.status
    }

    pub fn public_message(&self) -> &str {
        &self.message
    }

    fn transport(error: impl fmt::Display) -> Self {
        Self {
            status: None,
            message: format!("Exec Config request failed: {error}"),
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self {
            status: Some(StatusCode::BAD_GATEWAY),
            message: message.into(),
        }
    }
}

impl fmt::Display for ExecConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ExecConfigError {}

#[derive(Clone)]
pub struct ExecConfigClient {
    http: Client,
}

impl ExecConfigClient {
    pub fn new(timeout_secs: u64) -> Result<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .no_proxy()
            .build()
            .context("failed to build Exec Config HTTP client")?;
        Ok(Self { http })
    }

    pub async fn list_strategies(
        &self,
        base_url: &str,
        family: ExecutionFamily,
    ) -> std::result::Result<Vec<String>, ExecConfigError> {
        let mut url = endpoint(base_url, "strategies")?;
        url.query_pairs_mut()
            .append_pair("execution_family", family.config_api_name());
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(ExecConfigError::transport)?;
        let payload: StrategyIndexResponse = decode_response(response).await?;
        for name in &payload.strategies {
            validate_strategy_name(name).map_err(ExecConfigError::invalid)?;
        }
        let mut strategies = payload.strategies;
        strategies.sort();
        strategies.dedup();
        Ok(strategies)
    }

    pub async fn load_strategy(
        &self,
        source_id: &str,
        base_url: &str,
        strategy_name: &str,
        algorithm: ExecutionAlgorithm,
    ) -> std::result::Result<OrderStrategyView, ExecConfigError> {
        validate_strategy_name(strategy_name).map_err(ExecConfigError::invalid)?;
        let mut url = endpoint(base_url, "strategy")?;
        url.query_pairs_mut().append_pair("name", strategy_name);
        url.query_pairs_mut()
            .append_pair("execution_family", algorithm.family().config_api_name());
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(ExecConfigError::transport)?;
        let payload: StrategyResponse = decode_response(response).await?;
        if !payload.exists {
            return Err(ExecConfigError {
                status: Some(StatusCode::NOT_FOUND),
                message: "strategy config was not found".to_string(),
            });
        }
        if payload.strategy_name != strategy_name {
            return Err(ExecConfigError::invalid(
                "Exec Config returned a different strategy_name",
            ));
        }
        let decoded = decode_runtime_config(payload.config, algorithm.family())?;
        let order_parameters = decoded.order_parameters;
        order_parameters
            .validate()
            .map_err(ExecConfigError::invalid)?;
        let target_count = decoded.targets.len();
        let nonzero_target_count = decoded
            .targets
            .values()
            .filter(|target| target.qty.abs() > 0.0)
            .count();
        Ok(OrderStrategyView {
            source_id: source_id.to_string(),
            strategy_name: strategy_name.to_string(),
            order_parameters,
            symbol_overrides: decoded.symbol_overrides,
            updated_at_us: decoded.updated_at_us,
            target_count,
            nonzero_target_count,
        })
    }

    pub async fn save_order_parameters(
        &self,
        source_id: &str,
        base_url: &str,
        request: &SaveOrderParametersRequest,
    ) -> std::result::Result<OrderStrategyView, ExecConfigError> {
        validate_strategy_name(&request.strategy_name).map_err(ExecConfigError::invalid)?;
        request
            .order_parameters
            .validate()
            .map_err(ExecConfigError::invalid)?;
        if request
            .expected_updated_at_us
            .is_some_and(|value| value <= 0)
        {
            return Err(ExecConfigError::invalid(
                "expected_updated_at_us must be positive when present",
            ));
        }
        let url = endpoint(base_url, "order-parameters")?;
        let family = request.order_parameters.algorithm.family();
        let response = self
            .http
            .post(url)
            .json(&UpstreamSaveRequest {
                strategy_name: &request.strategy_name,
                execution_family: family.config_api_name(),
                expected_updated_at_us: request.expected_updated_at_us,
                order_parameters: runtime_order_parameters(&request.order_parameters)?,
            })
            .send()
            .await
            .map_err(ExecConfigError::transport)?;
        let payload: SaveResponse = decode_response(response).await?;
        if payload.strategy_name != request.strategy_name {
            return Err(ExecConfigError::invalid(
                "Exec Config returned a different strategy_name",
            ));
        }
        let order_parameters = decode_runtime_order_parameters(payload.order_parameters, family)?;
        order_parameters
            .validate()
            .map_err(ExecConfigError::invalid)?;
        Ok(OrderStrategyView {
            source_id: source_id.to_string(),
            strategy_name: payload.strategy_name,
            order_parameters,
            symbol_overrides: payload.symbol_overrides,
            updated_at_us: Some(payload.updated_at_us),
            target_count: 0,
            nonzero_target_count: 0,
        })
    }
}

struct DecodedRuntimeConfig {
    order_parameters: OrderParameters,
    symbol_overrides: BTreeMap<String, serde_json::Value>,
    targets: BTreeMap<String, TargetPosition>,
    updated_at_us: Option<i64>,
}

fn decode_runtime_config(
    value: serde_json::Value,
    family: ExecutionFamily,
) -> std::result::Result<DecodedRuntimeConfig, ExecConfigError> {
    match family {
        ExecutionFamily::BatchExec => {
            let config: ExecConfigPayload = serde_json::from_value(value)
                .map_err(|error| ExecConfigError::invalid(error.to_string()))?;
            Ok(DecodedRuntimeConfig {
                order_parameters: config.order_parameters(),
                symbol_overrides: serialize_batch_overrides(config.symbol_overrides)?,
                targets: config.targets,
                updated_at_us: config.updated_at_us,
            })
        }
        ExecutionFamily::ChaseExec => {
            let config: ChaseExecConfigPayload = serde_json::from_value(value)
                .map_err(|error| ExecConfigError::invalid(error.to_string()))?;
            let parameters = OrderParameters {
                algorithm: ExecutionAlgorithm::Chase,
                chase: config.order_parameters(),
                ..OrderParameters::default()
            };
            Ok(DecodedRuntimeConfig {
                order_parameters: parameters,
                symbol_overrides: config.symbol_overrides,
                targets: config.targets,
                updated_at_us: config.updated_at_us,
            })
        }
    }
}

fn decode_runtime_order_parameters(
    value: serde_json::Value,
    family: ExecutionFamily,
) -> std::result::Result<OrderParameters, ExecConfigError> {
    Ok(decode_runtime_config(value, family)?.order_parameters)
}

fn runtime_order_parameters(
    parameters: &OrderParameters,
) -> std::result::Result<serde_json::Value, ExecConfigError> {
    match parameters.algorithm.family() {
        ExecutionFamily::BatchExec => {
            let mut value = serde_json::json!({
                "algorithm": parameters.algorithm,
                "pov": parameters.pov,
                "single_order_usdt": parameters.single_order_usdt,
                "orders_per_batch": parameters.orders_per_batch,
                "max_batch": parameters.max_batch,
                "maker_price_anchor": parameters.maker_price_anchor,
                "tick_spacing": parameters.tick_spacing,
                "batch_interval_ms": parameters.batch_interval_ms,
                "maker_timeout_ms": parameters.maker_timeout_ms,
                "max_maker_requotes": parameters.max_maker_requotes,
                "target_tolerance_usdt": parameters.target_tolerance_usdt,
            });
            if parameters.algorithm == ExecutionAlgorithm::PacedTwap {
                value["twap_minutes"] = parameters.twap_minutes.into();
            }
            if parameters.algorithm == ExecutionAlgorithm::Grid {
                value["grid"] =
                    serde_json::to_value(&parameters.grid).map_err(ExecConfigError::transport)?;
            }
            Ok(value)
        }
        ExecutionFamily::ChaseExec => {
            serde_json::to_value(&parameters.chase).map_err(ExecConfigError::transport)
        }
    }
}

fn serialize_batch_overrides(
    overrides: BTreeMap<String, OrderParameterOverrides>,
) -> std::result::Result<BTreeMap<String, serde_json::Value>, ExecConfigError> {
    overrides
        .into_iter()
        .map(|(symbol, value)| {
            serde_json::to_value(value)
                .map(|value| (symbol, value))
                .map_err(ExecConfigError::transport)
        })
        .collect()
}

fn endpoint(base_url: &str, path: &str) -> std::result::Result<Url, ExecConfigError> {
    let mut base = Url::parse(base_url).map_err(ExecConfigError::transport)?;
    if !base.path().ends_with('/') {
        base.set_path(&format!("{}/", base.path()));
    }
    base.join(&format!("api/{path}"))
        .map_err(ExecConfigError::transport)
}

async fn decode_response<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
) -> std::result::Result<T, ExecConfigError> {
    let status = response.status();
    if !status.is_success() {
        let message = response
            .json::<UpstreamErrorResponse>()
            .await
            .ok()
            .and_then(|payload| payload.error)
            .unwrap_or_else(|| format!("Exec Config returned HTTP {status}"));
        return Err(ExecConfigError {
            status: Some(status),
            message,
        });
    }
    response.json().await.map_err(ExecConfigError::transport)
}

pub fn validate_strategy_name(name: &str) -> std::result::Result<(), String> {
    if name == crate::bnb_auto::HEDGE_STRATEGY {
        return Err("strategy_name is reserved for BNB reserve management".into());
    }
    validate_runtime_strategy_name(name)
}

pub(crate) fn validate_runtime_strategy_name(name: &str) -> std::result::Result<(), String> {
    let valid_len = !name.is_empty() && name.len() <= 256;
    let mut bytes = name.bytes();
    let valid_first = bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric());
    let valid_rest =
        bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if !valid_len || !valid_first || !valid_rest {
        return Err("strategy_name has an invalid format".to_string());
    }
    if matches!(
        name,
        "strategy_names" | "removed_strategy_names" | "SYSTEM_POSITION_CLOSE"
    ) {
        return Err("strategy_name is reserved".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_parameters() -> OrderParameters {
        OrderParameters {
            single_order_usdt: 100.0,
            orders_per_batch: 3,
            max_batch: 20,
            maker_price_anchor: "own_best".to_string(),
            tick_spacing: 1,
            batch_interval_ms: 500,
            maker_timeout_ms: 12_000,
            max_maker_requotes: 2,
            target_tolerance_usdt: 10.0,
            ..OrderParameters::default()
        }
    }

    #[test]
    fn explicit_clear_round_trips_without_turning_numeric_zero_into_a_command() {
        for input in [
            serde_json::json!("clear"),
            serde_json::json!({"qty":"clear","signal":-1}),
        ] {
            let target: TargetPosition = serde_json::from_value(input).unwrap();
            assert!(target.clear);
            assert_eq!(target.qty, 0.0);
            let output = serde_json::to_value(target).unwrap();
            assert_eq!(output["qty"], "clear");
            assert_eq!(
                serde_json::from_value::<TargetPosition>(output).unwrap(),
                target
            );
        }
        let numeric: TargetPosition =
            serde_json::from_value(serde_json::json!({"qty":0.0})).unwrap();
        assert!(!numeric.clear);
        assert_eq!(serde_json::to_value(numeric).unwrap()["qty"], 0.0);
        for input in [
            serde_json::json!({"qty":"close"}),
            serde_json::json!({"qty":"clear","signal":3}),
            serde_json::json!({"qty":null}),
        ] {
            assert!(serde_json::from_value::<TargetPosition>(input).is_err());
        }
    }

    #[test]
    fn coin_symbols_roundtrip_between_catalog_and_exchange_contracts() {
        assert_eq!(normalize_exec_symbol(" btcusd_perp ").unwrap(), "BTCUSD");
        assert_eq!(binance_coin_wire_symbol("BTCUSD").unwrap(), "BTCUSD_PERP");
        assert_eq!(normalize_exec_symbol("btcusdc").unwrap(), "BTCUSDC");
        assert_eq!(normalize_exec_symbol("btcusdt").unwrap(), "BTCUSDT");
        assert!(binance_coin_wire_symbol("ETHUSD261225").is_err());
        assert!(normalize_exec_symbol("ETHUSD_261225").is_err());
        assert!(binance_coin_wire_symbol("BTCUSDT").is_err());
        assert!(binance_coin_wire_symbol("BTCUSDC").is_err());
        assert!(normalize_exec_symbol("BTC_USDT").is_err());
        assert!(normalize_exec_symbol("BTCUSD_PERP_EXTRA").is_err());
    }

    #[test]
    fn paced_twap_catalog_and_runtime_resolve_base_and_symbol_durations() {
        let base = valid_parameters();
        let mut legacy = serde_json::to_value(&base).unwrap();
        legacy.as_object_mut().unwrap().remove("twap_minutes");
        assert_eq!(
            serde_json::from_value::<OrderParameters>(legacy)
                .unwrap()
                .twap_minutes,
            5
        );
        assert!(
            runtime_order_parameters(&base)
                .unwrap()
                .get("twap_minutes")
                .is_none()
        );
        for minutes in [1, 3, 4, 5, 12, 30, 60, 97, 1440, i32::MAX] {
            let paced = OrderParameters {
                algorithm: ExecutionAlgorithm::PacedTwap,
                twap_minutes: minutes,
                ..base.clone()
            };
            paced.validate().unwrap();
            let wire = runtime_order_parameters(&paced).unwrap();
            assert_eq!(wire["algorithm"], "paced_twap");
            assert_eq!(wire["twap_minutes"], minutes);
            assert_eq!(
                decode_runtime_order_parameters(wire, paced.algorithm.family()).unwrap(),
                paced
            );
            let overrides = OrderParameterOverrides::from_templates(&base, &paced);
            assert_eq!(overrides.twap_minutes, Some(minutes));
            assert_eq!(overrides.apply_to(&base), paced);
            assert!(OrderParameterOverrides::from_templates(&paced, &paced).is_empty());
            let other = OrderParameters {
                twap_minutes: if minutes == 3 { 5 } else { 3 },
                ..paced.clone()
            };
            let overrides = OrderParameterOverrides::from_templates(&paced, &other);
            assert!(overrides.algorithm.is_none());
            assert_eq!(overrides.apply_to(&paced), other);
        }
        for minutes in [-1, 0] {
            let invalid = OrderParameters {
                algorithm: ExecutionAlgorithm::PacedTwap,
                twap_minutes: minutes,
                ..base.clone()
            };
            assert!(invalid.validate().is_err());
        }
        for invalid in [serde_json::json!(1.5), serde_json::json!(2_147_483_648_i64)] {
            let mut wire = serde_json::to_value(&base).unwrap();
            wire["twap_minutes"] = invalid;
            assert!(serde_json::from_value::<OrderParameters>(wire).is_err());
        }
    }

    #[test]
    fn grid_catalog_overrides_and_runtime_roundtrip() {
        let base = valid_parameters();
        let mut grid = base.clone();
        grid.algorithm = ExecutionAlgorithm::Grid;
        grid.grid.spot.orders_per_batch = 2;
        grid.grid.spot.maker_timeout_ms = 2000;
        grid.grid.futures.orders_per_batch = 5;
        grid.grid.futures.maker_timeout_ms = 9000;
        grid.grid.spot.vol_multiplier = 0.5;
        grid.grid.spot.max_maker_requotes = None;
        grid.grid.futures.vol_multiplier = 2.0;
        grid.grid.futures.max_maker_requotes = Some(4);
        grid.validate().unwrap();
        assert_eq!(grid.algorithm.family(), ExecutionFamily::BatchExec);
        assert!(!grid.algorithm.is_experimental());
        let overrides = OrderParameterOverrides::from_templates(&base, &grid);
        overrides.validate().unwrap();
        assert_eq!(overrides.apply_to(&base), grid);
        let wire = runtime_order_parameters(&grid).unwrap();
        assert_eq!(wire["algorithm"], "grid");
        assert_eq!(
            wire["grid"]["spot"]["orders_per_batch"],
            serde_json::json!(2)
        );
        assert_eq!(
            decode_runtime_order_parameters(wire, ExecutionFamily::BatchExec).unwrap(),
            grid
        );
        grid.grid.futures.orders_per_batch = 0;
        assert!(grid.validate().is_err());
        grid.grid = GridParameters::default();
        grid.grid.spot.maker_timeout_ms = 0;
        assert!(grid.validate().is_err());
        assert!(
            serde_json::from_value::<GridParameters>(
                serde_json::json!({"futures":{"max_maker_requotes":-1}})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<GridParameters>(
                serde_json::json!({"open_buy_vol_scale":[0,1]})
            )
            .is_err()
        );
    }

    #[test]
    fn grid_controls_preserve_defaults_and_reject_invalid_market_values() {
        let defaults: GridParameters = serde_json::from_str(r#"{"spot":{},"futures":{}}"#).unwrap();
        assert_eq!(defaults.spot.max_maker_requotes, Some(2));
        assert_eq!(defaults.futures.max_maker_requotes, None);
        assert_eq!(defaults.spot.vol_multiplier, 1.0);
        assert_eq!(defaults.futures.vol_multiplier, 1.0);
        for cash in [true, false] {
            for value in [0.0, -1.0, f64::NAN, f64::INFINITY] {
                let mut grid = defaults.clone();
                if cash {
                    grid.spot.vol_multiplier = value;
                } else {
                    grid.futures.vol_multiplier = value;
                }
                assert!(grid.validate().is_err());
            }
            let mut grid = defaults.clone();
            if cash {
                grid.spot.max_maker_requotes = Some(u32::MAX);
            } else {
                grid.futures.max_maker_requotes = Some(u32::MAX);
            }
            assert!(grid.validate().is_err());
        }
    }

    #[test]
    fn validates_order_parameters() {
        assert!(valid_parameters().validate().is_ok());
        let mut invalid = valid_parameters();
        invalid.orders_per_batch = 0;
        assert!(invalid.validate().is_err());
        let mut invalid = valid_parameters();
        invalid.max_batch = 0;
        assert!(invalid.validate().is_err());
        let mut invalid = valid_parameters();
        invalid.maker_price_anchor = "mid".to_string();
        assert!(invalid.validate().is_err());

        let mut pov = valid_parameters();
        pov.algorithm = ExecutionAlgorithm::Pov;
        pov.pov.participation_rate = 0.25;
        assert!(pov.validate().is_ok());
        pov.pov.limit_price = Some(100.0);
        assert!(pov.validate().is_err());

        let mut chase = valid_parameters();
        chase.algorithm = ExecutionAlgorithm::Chase;
        chase.chase.maker_recenter_trigger_bps = 0.0;
        assert!(chase.validate().is_ok());
        chase.chase.max_open_batches = 0;
        assert!(chase.validate().is_err());
    }

    #[test]
    fn only_pov_and_chase_are_experimental() {
        assert!(!ExecutionAlgorithm::Batch.is_experimental());
        assert!(ExecutionAlgorithm::Pov.is_experimental());
        assert!(ExecutionAlgorithm::Chase.is_experimental());
    }

    #[test]
    fn symbol_overrides_replace_only_their_defined_fields() {
        let defaults = valid_parameters();
        let overrides = OrderParameterOverrides {
            single_order_usdt: Some(250.0),
            maker_price_anchor: Some("opposite_best_plus_one_tick".to_string()),
            ..Default::default()
        };
        let effective = overrides.apply_to(&defaults);
        assert_eq!(effective.single_order_usdt, 250.0);
        assert_eq!(effective.maker_price_anchor, "opposite_best_plus_one_tick");
        assert_eq!(effective.orders_per_batch, defaults.orders_per_batch);

        let unicode_map = BTreeMap::from([("龙虾USDT".to_string(), overrides.clone())]);
        assert!(validate_symbol_order_parameter_overrides(&unicode_map).is_ok());
        let map = BTreeMap::from([("BTCUSDT".to_string(), overrides)]);
        assert!(validate_symbol_order_parameter_overrides(&map).is_ok());
        let invalid_symbol = BTreeMap::from([("btc-usdt".to_string(), Default::default())]);
        assert!(validate_symbol_order_parameter_overrides(&invalid_symbol).is_err());
        let empty_override = BTreeMap::from([("BTCUSDT".to_string(), Default::default())]);
        assert!(validate_symbol_order_parameter_overrides(&empty_override).is_err());

        let selected = OrderParameters {
            single_order_usdt: 250.0,
            max_maker_requotes: 0,
            ..defaults.clone()
        };
        let derived = OrderParameterOverrides::from_templates(&defaults, &selected);
        assert_eq!(derived.single_order_usdt, Some(250.0));
        assert_eq!(derived.max_maker_requotes, Some(0));
        assert_eq!(derived.orders_per_batch, None);
        assert_eq!(derived.apply_to(&defaults), selected);

        let chase_defaults = ChaseParameters::default();
        let mut chase_selected = chase_defaults.clone();
        chase_selected.batch_floor_usdt = 250.0;
        chase_selected.strategy_order_rate_limit_per_min = 60;
        chase_selected.strategy_order_rate_limit_10s = 15;
        let chase_derived =
            ChaseParameterOverrides::from_templates(&chase_defaults, &chase_selected);
        let encoded = serde_json::to_value(chase_derived).unwrap();
        assert_eq!(encoded["batch_floor_usdt"], 250.0);
        assert!(encoded.get("strategy_order_rate_limit_per_min").is_none());
        assert!(encoded.get("strategy_order_rate_limit_10s").is_none());
    }

    #[test]
    fn legacy_order_parameters_default_max_batch() {
        let mut payload = serde_json::to_value(valid_parameters()).unwrap();
        payload.as_object_mut().unwrap().remove("max_batch");
        payload
            .as_object_mut()
            .unwrap()
            .remove("signal_execution_enabled");
        let decoded: OrderParameters = serde_json::from_value(payload).unwrap();
        assert_eq!(decoded.max_batch, 20);
        assert!(decoded.signal_execution_enabled);
    }

    #[test]
    fn save_payload_rejects_targets() {
        let payload = serde_json::json!({
            "strategy_name": "cta_alpha",
            "expected_updated_at_us": 1,
            "order_parameters": {
                "single_order_usdt": 100.0,
                "orders_per_batch": 3,
                "max_batch": 20,
                "maker_price_anchor": "own_best",
                "tick_spacing": 1,
                "batch_interval_ms": 500,
                "maker_timeout_ms": 12000,
                "max_maker_requotes": 2,
                "target_tolerance_usdt": 10.0,
                "targets": {"BTCUSDT": 1.0}
            }
        });
        assert!(serde_json::from_value::<SaveOrderParametersRequest>(payload).is_err());
    }

    #[test]
    fn grid_parameters_only_travel_with_the_grid_algorithm() {
        let mut defaults = valid_parameters();
        defaults.grid.futures.maker_timeout_ms = 2000;
        for algorithm in [
            ExecutionAlgorithm::Batch,
            ExecutionAlgorithm::Pov,
            ExecutionAlgorithm::Ctaker,
        ] {
            defaults.algorithm = algorithm;
            assert!(
                runtime_order_parameters(&defaults)
                    .unwrap()
                    .get("grid")
                    .is_none()
            );
            let mut selected = defaults.clone();
            selected.grid.futures.maker_timeout_ms = 3000;
            assert!(
                OrderParameterOverrides::from_templates(&defaults, &selected)
                    .grid
                    .is_none()
            );
            // A Grid override carries its entire settings even if they match
            // unused Grid fields of the non-Grid base template.
            selected.algorithm = ExecutionAlgorithm::Grid;
            selected.grid = defaults.grid.clone();
            let overrides = OrderParameterOverrides::from_templates(&defaults, &selected);
            assert_eq!(overrides.grid, Some(selected.grid.clone()));
            let wire = runtime_order_parameters(&defaults).unwrap();
            let runtime_defaults =
                decode_runtime_order_parameters(wire, ExecutionFamily::BatchExec).unwrap();
            assert_eq!(overrides.apply_to(&runtime_defaults).grid, selected.grid);
        }
        defaults.algorithm = ExecutionAlgorithm::Grid;
        assert_eq!(
            runtime_order_parameters(&defaults).unwrap()["grid"]["futures"]["maker_timeout_ms"],
            2000
        );
    }

    #[test]
    fn runtime_parameters_use_the_selected_family_contract() {
        let mut ctaker = valid_parameters();
        ctaker.algorithm = ExecutionAlgorithm::Ctaker;
        assert!(!ctaker.algorithm.is_experimental());
        assert_eq!(ctaker.algorithm.family(), ExecutionFamily::BatchExec);
        let encoded = runtime_order_parameters(&ctaker).unwrap();
        assert_eq!(encoded["algorithm"], "ctaker");
        let decoded = decode_runtime_order_parameters(encoded, ExecutionFamily::BatchExec).unwrap();
        assert_eq!(decoded.algorithm, ExecutionAlgorithm::Ctaker);

        let mut pov = valid_parameters();
        pov.algorithm = ExecutionAlgorithm::Pov;
        pov.pov.participation_rate = 0.2;
        let encoded = runtime_order_parameters(&pov).unwrap();
        assert_eq!(encoded["algorithm"], "pov");
        assert!(encoded.get("signal_execution_enabled").is_none());
        assert_eq!(encoded["pov"]["participation_rate"], 0.2);
        assert!(encoded.get("chase").is_none());

        let mut chase = valid_parameters();
        chase.algorithm = ExecutionAlgorithm::Chase;
        chase.chase.max_batch = 8;
        chase.chase.max_open_batches = 3;
        chase.chase.strategy_order_rate_limit_per_min = 60;
        chase.chase.strategy_order_rate_limit_10s = 15;
        let encoded = runtime_order_parameters(&chase).unwrap();
        assert!(encoded.get("signal_execution_enabled").is_none());
        assert_eq!(encoded["max_batch"], 8);
        assert_eq!(encoded["max_open_batches"], 3);
        assert_eq!(encoded["strategy_order_rate_limit_per_min"], 60);
        assert_eq!(encoded["strategy_order_rate_limit_10s"], 15);
        assert!(encoded.get("algorithm").is_none());
        assert!(encoded.get("orders_per_batch").is_none());

        let decoded = decode_runtime_order_parameters(encoded, ExecutionFamily::ChaseExec).unwrap();
        assert_eq!(decoded.algorithm, ExecutionAlgorithm::Chase);
        assert_eq!(decoded.chase.max_batch, 8);
        assert_eq!(decoded.chase.max_open_batches, 3);
        assert_eq!(decoded.chase.strategy_order_rate_limit_per_min, 60);
        assert_eq!(decoded.chase.strategy_order_rate_limit_10s, 15);
        assert!(decoded.signal_execution_enabled);
    }

    #[test]
    fn chase_runtime_contract_rejects_removed_fixed_usdt_fields() {
        let value = serde_json::json!({
            "single_order_usdt": 100.0,
            "max_open_usdt": 200.0,
            "maker_recenter_trigger_bps": 5.0,
            "maker_amend_cooldown_ms": 0,
            "maker_timeout_sec": 120,
            "target_tolerance_usdt": 10.0
        });
        assert!(decode_runtime_order_parameters(value, ExecutionFamily::ChaseExec).is_err());
    }

    #[test]
    fn validates_strategy_names() {
        assert!(validate_strategy_name("CTA_SK_01.alpha").is_ok());
        assert!(validate_strategy_name("../strategy").is_err());
        assert!(validate_strategy_name("SYSTEM_POSITION_CLOSE").is_err());
    }

    #[test]
    fn target_position_accepts_legacy_qty_and_signal_object() {
        let legacy: TargetPosition = serde_json::from_value(serde_json::json!(-0.006)).unwrap();
        assert_eq!(
            legacy,
            TargetPosition {
                clear: false,
                qty: -0.006,
                signal: 0
            }
        );
        let object: TargetPosition = serde_json::from_value(serde_json::json!({
            "qty": -0.54,
            "signal": -1
        }))
        .unwrap();
        assert_eq!(
            object,
            TargetPosition {
                clear: false,
                qty: -0.54,
                signal: -1
            }
        );
        let omitted: TargetPosition =
            serde_json::from_value(serde_json::json!({ "qty": 1.0 })).unwrap();
        assert_eq!(omitted.signal, 0);
        assert!(
            serde_json::from_value::<TargetPosition>(serde_json::json!({
                "qty": 1.0,
                "signal": 3
            }))
            .is_err()
        );
    }
}

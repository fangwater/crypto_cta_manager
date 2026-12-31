use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use compact_str::CompactString;
use itertools::Itertools;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::config::{AppConfig, FeeRates, SourceConfig};
use crate::model::{
    INTERNAL_CROSS_ORDER_TYPE_CODE, TRADE_UPDATES_CF, TRADE_UPDATES_UNMATCHED_CF,
    UniformOrderEvent, decode_trade_update, decode_uniform_order, venue_name,
};
use crate::rocks_source;
use crate::snapshot::{PositionSnapshot, StrategyPositionSnapshot};

mod aggregate;
pub mod allocation;
pub(crate) mod attribution;
pub mod daily;
mod event_text;
mod funding_estimate;
mod holdings;
pub mod minute_marks;
pub mod paced;
mod sampling;
mod segments;
use minute_marks::MinuteMarks;

pub type VenueMarkOverrides = BTreeMap<(String, i16), f64>;
pub type SourceMarkOverrides = BTreeMap<String, VenueMarkOverrides>;
pub type SourcePositionSnapshots = BTreeMap<String, PositionSnapshot>;
pub type SourceStrategyPositionSnapshots = BTreeMap<String, StrategyPositionSnapshot>;

/// Disposable analysis projection. Raw order records stay in Exec RocksDB;
/// BBO payloads, status strings and unused timestamps need not stay in RAM.
/// Millions of recent fills are resident, so values implied by another field
/// (receive key, venue name) are derived instead of stored.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NavEvent {
    // Present only when the key differs from the zero-padded `event_ts_us`.
    logical_key: Option<Box<CompactString>>,
    pub event_ts_us: i64,
    pub create_ts_us: i64,
    pub update_ts_us: i64,
    pub signal_ts_us: i64,
    pub symbol: event_text::Label,
    pub client_order_id: i64,
    pub price: f64,
    pub amount_update: f64,
    pub from_key_text: event_text::Owner,
    pub venue_code: i16,
    pub order_type_code: i16,
    pub side_code: i16,
    pub fill_liquidity: Option<crate::model::FillLiquidity>,
    /// Joined role for a legacy fill; the complete exchange report is discarded.
    pub report_liquidity: Option<crate::model::FillLiquidity>,
}

/// Complete field set in its persisted tuple order. Restart certificates embed
/// it, so the layout must not follow changes to the resident struct.
#[derive(Serialize, Deserialize)]
pub(crate) struct NavEventFields {
    pub record_key: CompactString,
    pub event_ts_us: i64,
    pub create_ts_us: i64,
    pub update_ts_us: i64,
    pub signal_ts_us: i64,
    pub symbol: event_text::Label,
    pub client_order_id: i64,
    pub venue_code: i16,
    pub venue: std::borrow::Cow<'static, str>,
    pub order_type_code: i16,
    pub side_code: i16,
    #[serde(with = "event_float_bits")]
    pub price: f64,
    #[serde(with = "event_float_bits")]
    pub amount_update: f64,
    pub from_key_text: event_text::Owner,
    pub fill_liquidity: Option<crate::model::FillLiquidity>,
    pub report_liquidity: Option<crate::model::FillLiquidity>,
}

impl From<NavEventFields> for NavEvent {
    fn from(fields: NavEventFields) -> Self {
        let mut event = Self {
            logical_key: None,
            event_ts_us: fields.event_ts_us,
            create_ts_us: fields.create_ts_us,
            update_ts_us: fields.update_ts_us,
            signal_ts_us: fields.signal_ts_us,
            symbol: fields.symbol,
            client_order_id: fields.client_order_id,
            price: fields.price,
            amount_update: fields.amount_update,
            from_key_text: fields.from_key_text,
            venue_code: fields.venue_code,
            order_type_code: fields.order_type_code,
            side_code: fields.side_code,
            fill_liquidity: fields.fill_liquidity,
            report_liquidity: fields.report_liquidity,
        };
        debug_assert_eq!(event.venue(), fields.venue);
        event.set_record_key(fields.record_key);
        event
    }
}

impl Serialize for NavEvent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        NavEventFields {
            record_key: self.record_key(),
            event_ts_us: self.event_ts_us,
            create_ts_us: self.create_ts_us,
            update_ts_us: self.update_ts_us,
            signal_ts_us: self.signal_ts_us,
            symbol: self.symbol.clone(),
            client_order_id: self.client_order_id,
            venue_code: self.venue_code,
            venue: self.venue(),
            order_type_code: self.order_type_code,
            side_code: self.side_code,
            price: self.price,
            amount_update: self.amount_update,
            from_key_text: self.from_key_text.clone(),
            fill_liquidity: self.fill_liquidity,
            report_liquidity: self.report_liquidity,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for NavEvent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        NavEventFields::deserialize(deserializer).map(Into::into)
    }
}

// Scratch ordering must preserve factual IEEE values even in non-default builds.
mod event_float_bits {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(value.to_bits())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
        u64::deserialize(deserializer).map(f64::from_bits)
    }
}

fn time_key(ts_us: i64) -> CompactString {
    // Twenty digits fit inline, without an allocation.
    compact_str::format_compact!("{ts_us:020}")
}

impl NavEvent {
    pub(crate) fn record_key(&self) -> CompactString {
        match &self.logical_key {
            Some(key) => key.as_ref().clone(),
            None => time_key(self.event_ts_us),
        }
    }

    fn set_record_key(&mut self, key: CompactString) {
        self.logical_key = (key != time_key(self.event_ts_us)).then(|| Box::new(key));
    }

    fn cmp_record_key(&self, other: &Self) -> Ordering {
        if self.logical_key.is_none()
            && other.logical_key.is_none()
            && self.event_ts_us >= 0
            && other.event_ts_us >= 0
        {
            // Zero-padded keys order exactly like their timestamps.
            return self.event_ts_us.cmp(&other.event_ts_us);
        }
        self.record_key().cmp(&other.record_key())
    }

    pub(crate) fn venue(&self) -> std::borrow::Cow<'static, str> {
        match u8::try_from(self.venue_code) {
            Ok(code) => crate::model::venue_label(code),
            Err(_) => self.venue_code.to_string().into(),
        }
    }

    fn liquidity_key(&self) -> LiquidityOrderKey {
        (
            self.symbol.as_str().into(),
            self.venue_code,
            self.client_order_id,
        )
    }
}

impl From<UniformOrderEvent> for NavEvent {
    fn from(event: UniformOrderEvent) -> Self {
        NavEventFields {
            record_key: event.record_key.into(),
            event_ts_us: event.event_ts_us,
            create_ts_us: event.create_ts_us,
            update_ts_us: event.update_ts_us,
            signal_ts_us: event.signal_ts_us,
            symbol: crate::exec_routing::target_symbol(&event.symbol, event.venue_code).into(),
            client_order_id: event.client_order_id,
            venue_code: event.venue_code,
            venue: event.venue.into(),
            order_type_code: event.order_type_code,
            side_code: event.side_code,
            price: event.price,
            amount_update: event.amount_update,
            from_key_text: event.from_key_text.as_str().into(),
            fill_liquidity: event.fill_liquidity,
            report_liquidity: None,
        }
        .into()
    }
}

impl From<UniformOrderEvent> for Arc<NavEvent> {
    fn from(event: UniformOrderEvent) -> Self {
        Arc::new(event.into())
    }
}

#[derive(Clone, Debug, Default)]
pub struct NavSourceHistory {
    allocations: Arc<Vec<allocation::AllocationSnapshot>>,
    events: im::Vector<Arc<NavEvent>>,
    liquidity_by_order: LiquidityByOrder,
    revision: u64,
    retained_from_us: Option<i64>,
    checkpoint_epoch: u64,
    cold_generation: Option<[u8; 32]>,
    source_identity: Option<Vec<u8>>,
    source_revision: u64,
    funding_starts: BTreeMap<String, i64>,
    symbol_index_events: Vec<Arc<NavEvent>>,
    read_limits: BTreeMap<String, Option<Vec<u8>>>,
    change: Option<Arc<HistoryChange>>,
}

static HISTORY_REVISION: AtomicU64 = AtomicU64::new(1);

#[derive(Default, Serialize, Deserialize)]
struct HistoryMetadata {
    funding_starts: BTreeMap<String, i64>,
    representatives: BTreeMap<(String, i16), [Option<Arc<NavEvent>>; 3]>,
}

impl HistoryMetadata {
    fn from_history(history: &NavSourceHistory) -> Self {
        let mut result = Self {
            funding_starts: history.funding_starts.clone(),
            ..Self::default()
        };
        for event in &history.symbol_index_events {
            result.observe(event);
        }
        result
    }

    fn observe(&mut self, event: &Arc<NavEvent>) {
        let e = event.as_ref();
        if e.venue_code == 1 && (e.symbol.ends_with("USDT") || e.symbol.ends_with("USDC")) {
            if let Some(ts) = [e.create_ts_us, e.event_ts_us, e.update_ts_us]
                .into_iter()
                .find(|ts| *ts > 0)
            {
                self.funding_starts
                    .entry(e.symbol.as_str().to_owned())
                    .and_modify(|old| *old = (*old).min(ts))
                    .or_insert(ts);
            }
        }
        let slots = self
            .representatives
            .entry((e.symbol.as_str().to_owned(), e.venue_code))
            .or_default();
        if slots[0]
            .as_ref()
            .is_none_or(|old| e.event_ts_us < old.event_ts_us)
        {
            slots[0] = Some(event.clone());
        }
        if e.amount_update > 0.0 {
            if slots[1]
                .as_ref()
                .is_none_or(|old| fifo_ts_us(e) < fifo_ts_us(old))
            {
                slots[1] = Some(event.clone());
            }
            if slots[2]
                .as_ref()
                .is_none_or(|old| fifo_ts_us(e) > fifo_ts_us(old))
            {
                slots[2] = Some(event.clone());
            }
        }
    }

    fn attach(self, history: &mut NavSourceHistory) {
        history.funding_starts = self.funding_starts;
        history.symbol_index_events = self
            .representatives
            .into_values()
            .flatten()
            .flatten()
            .collect();
    }
}

fn joined_role(role: LiquidityRole) -> crate::model::FillLiquidity {
    match role {
        LiquidityRole::Maker => crate::model::FillLiquidity::Maker,
        LiquidityRole::Taker => crate::model::FillLiquidity::Taker,
        LiquidityRole::Unknown | LiquidityRole::InternalCross => {
            crate::model::FillLiquidity::Unknown
        }
    }
}

#[derive(Debug)]
struct HistoryChange {
    previous_revision: u64,
    events: Vec<Arc<NavEvent>>,
    earliest_liquidity_fill_ts_us: Option<i64>,
    liquidity_changes: BTreeMap<LiquidityOrderKey, LiquidityRole>,
}

impl NavSourceHistory {
    #[cfg(test)]
    pub(crate) fn from_test_events(events: im::Vector<Arc<NavEvent>>) -> Self {
        Self {
            events,
            ..Default::default()
        }
    }

    pub(crate) fn funding_symbols(&self) -> BTreeMap<String, i64> {
        let mut symbols = self.funding_starts.clone();
        if self.retained_from_us.is_some() {
            // HistoryMetadata observed even the zero-fill orders before trimming.
            return symbols;
        }
        for event in &self.events {
            // Order decoding names venue 1 `BinanceFutures`; the source's
            // `binance-futures` configuration label is a different namespace.
            if event.venue_code == 1
                && (event.symbol.ends_with("USDT") || event.symbol.ends_with("USDC"))
            {
                // Historical observation begins when the order was created,
                // including orders that did not fill. Legacy records may omit
                // create_ts; use their factual receive/update timestamp then.
                let Some(start) = [event.create_ts_us, event.event_ts_us, event.update_ts_us]
                    .into_iter()
                    .find(|ts| *ts > 0)
                else {
                    continue;
                };
                symbols
                    .entry(event.symbol.as_str().to_owned())
                    .and_modify(|ts| *ts = (*ts).min(start))
                    .or_insert(start);
            }
        }
        symbols
    }
    pub(crate) fn events(&self) -> &im::Vector<Arc<NavEvent>> {
        &self.events
    }

    pub(crate) fn estimated_fee_quote(
        &self,
        source: &SourceConfig,
        event: &NavEvent,
    ) -> Result<f64> {
        let rates = source.nav_fee_rates()?;
        let rate = match liquidity_role_for_event(event, &self.liquidity_by_order) {
            LiquidityRole::Maker => rates.for_symbol(&event.symbol).0,
            LiquidityRole::Taker | LiquidityRole::Unknown => rates.for_symbol(&event.symbol).1,
            LiquidityRole::InternalCross => 0.0,
        };
        let fee = event.price * event.amount_update * rate;
        if !fee.is_finite() {
            bail!("fill estimated fee overflowed");
        }
        Ok(fee)
    }

    pub(crate) fn liquidity_role_name(&self, event: &NavEvent) -> &'static str {
        match liquidity_role_for_event(event, &self.liquidity_by_order) {
            LiquidityRole::Maker => "maker",
            LiquidityRole::Taker => "taker",
            LiquidityRole::Unknown => "unclassified",
            LiquidityRole::InternalCross => "internal_cross",
        }
    }
}

pub type NavSourceHistories = BTreeMap<String, NavSourceHistory>;

const NAV_TICK_INTERVAL_US: i64 = 15 * 60 * 1_000_000;
const BATCH_EXEC_FROM_KEY_PREFIX: &str = "batch_exec:";
const CHASE_EXEC_FROM_KEY_PREFIX: &str = "chase_exec:";
const INITIAL_POSITION_STRATEGY: &str = "__initial_position__";
pub const UNALLOCATED_STRATEGY: &str = "__unallocated__";
const UNATTRIBUTED_STRATEGY: &str = "__unattributed__";

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct NavTotals {
    pub fill_count: u64,
    pub volume_quote: f64,
    pub maker_fill_count: u64,
    pub maker_volume_quote: f64,
    pub taker_fill_count: u64,
    pub taker_volume_quote: f64,
    pub unknown_liquidity_fill_count: u64,
    pub unknown_liquidity_volume_quote: f64,
    pub realized_pnl_before_fee_quote: f64,
    pub estimated_trading_fee_quote: f64,
    pub realized_pnl_after_fee_quote: f64,
    pub floating_pnl_quote: f64,
    pub nav_change_before_fee_quote: f64,
    pub nav_change_after_fee_quote: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkPriceSource {
    LatestFill,
    InitialSnapshot,
    Override,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitialReferencePriceSource {
    Configured,
    FirstFill,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct VenueNavReport {
    pub venue_code: i16,
    pub venue: String,
    pub mark_price: f64,
    pub mark_price_source: MarkPriceSource,
    pub initial_quantity: f64,
    pub initial_reference_price: Option<f64>,
    pub initial_reference_price_source: Option<InitialReferencePriceSource>,
    pub long_quantity: f64,
    pub short_quantity: f64,
    pub net_quantity: f64,
    pub long_position_value_quote: f64,
    pub short_position_value_quote: f64,
    pub net_position_value_quote: f64,
    pub first_fill_ts_us: Option<i64>,
    pub last_fill_ts_us: Option<i64>,
    #[serde(flatten)]
    pub totals: NavTotals,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SymbolNavReport {
    pub symbol: String,
    pub venue_count: usize,
    pub initial_net_quantity: f64,
    pub long_quantity: f64,
    pub short_quantity: f64,
    pub net_quantity: f64,
    pub long_position_value_quote: f64,
    pub short_position_value_quote: f64,
    pub net_position_value_quote: f64,
    #[serde(flatten)]
    pub totals: NavTotals,
    pub venues: Vec<VenueNavReport>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SourceNavReport {
    pub source_id: String,
    pub account: String,
    pub configured_venue: String,
    pub estimated_fee_rate: Option<f64>,
    pub maker_fee_rate: Option<f64>,
    pub taker_fee_rate: Option<f64>,
    pub quote_fee_rates: BTreeMap<String, crate::config::QuoteFeeRates>,
    pub initial_position_snapshot_ts_us: Option<i64>,
    pub initial_position_count: usize,
    pub order_event_count: u64,
    pub ignored_at_or_before_snapshot_event_count: u64,
    pub ignored_non_fill_event_count: u64,
    pub first_fill_ts_us: Option<i64>,
    pub last_fill_ts_us: Option<i64>,
    #[serde(flatten)]
    pub totals: NavTotals,
    pub symbols: Vec<SymbolNavReport>,
    /// Derived account reports retain the factual execution-source reports.
    pub execution_sources: Vec<SourceNavReport>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AggregateSymbolNavReport {
    pub symbol: String,
    pub source_count: usize,
    pub venue_count: usize,
    pub initial_net_quantity: f64,
    pub long_quantity: f64,
    pub short_quantity: f64,
    pub net_quantity: f64,
    pub long_position_value_quote: f64,
    pub short_position_value_quote: f64,
    pub net_position_value_quote: f64,
    #[serde(flatten)]
    pub totals: NavTotals,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AggregateNavReport {
    #[serde(flatten)]
    pub totals: NavTotals,
    pub symbols: Vec<AggregateSymbolNavReport>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NavReport {
    pub valuation: &'static str,
    pub source_count: usize,
    pub aggregate: AggregateNavReport,
    pub sources: Vec<SourceNavReport>,
}

/// Restrict a reconstructed report to the sources visible to one Manager user.
/// Source reports are already fully materialized in the cache, so this keeps
/// authorization at the response boundary without touching Exec data.
pub fn restrict_report(report: &NavReport, allowed_source_ids: &BTreeSet<String>) -> NavReport {
    let sources = report
        .sources
        .iter()
        .filter(|source| allowed_source_ids.contains(&source.source_id))
        .cloned()
        .collect();
    aggregate_source_reports(sources)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct NavTimelinePoint {
    pub ts_us: i64,
    pub gross_position_value_quote: f64,
    pub net_position_value_quote: f64,
    #[serde(flatten)]
    pub totals: NavTotals,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SymbolNavTimeline {
    pub symbol: String,
    pub points: Vec<NavTimelinePoint>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StrategyNavTimeline {
    pub strategy: String,
    pub symbol_count: usize,
    pub gross_position_value_quote: f64,
    pub net_position_value_quote: f64,
    pub summary: NavTotals,
    pub points: Vec<NavTimelinePoint>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AlignedStrategySummary {
    pub totals: NavTotals,
    pub has_position: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct NavTimelineReport {
    pub valuation: &'static str,
    pub earliest_start_ts_us: i64,
    pub start_ts_us: i64,
    pub end_ts_us: i64,
    pub selected_source_ids: Vec<String>,
    pub available_symbols: Vec<String>,
    pub selected_symbols: Vec<String>,
    pub available_strategies: Vec<String>,
    pub summary: NavTotals,
    pub symbols: Vec<AggregateSymbolNavReport>,
    pub points: Vec<NavTimelinePoint>,
    pub symbol_points: Vec<SymbolNavTimeline>,
    pub strategy_points: Vec<StrategyNavTimeline>,
    pub sampled: bool,
    /// Window totals of CTA strategy buckets only; see [`is_cta_strategy`].
    #[serde(skip)]
    pub cta_summary: NavTotals,
    /// CTA-only totals at theoretical comparison endpoints.
    #[serde(skip)]
    pub aligned_cta_summaries: BTreeMap<i64, NavTotals>,
    /// Exact strategy values at comparison endpoints, independent of downsampling.
    #[serde(skip)]
    pub aligned_strategy_summaries: BTreeMap<i64, BTreeMap<String, AlignedStrategySummary>>,
}

impl NavTimelineReport {
    /// Opening inventory not allocated to any strategy is active in the window,
    /// so its CTA share cannot be separated from system or reserve holdings.
    pub fn has_unallocated_opening_inventory(&self) -> bool {
        self.strategy_points
            .iter()
            .any(|timeline| timeline.strategy == INITIAL_POSITION_STRATEGY)
    }
}

#[derive(Clone, Debug)]
pub struct NavTimelineRequest {
    pub start_ts_us: Option<i64>,
    pub end_ts_us: i64,
    pub selected_source_ids: Vec<String>,
    pub selected_symbols: Vec<String>,
    pub max_points: usize,
    pub tick_interval_us: Option<i64>,
}

impl NavTimelineRequest {
    /// Short account histories have the same boundary for every requested window.
    fn resolved_start_ts_us(&self, earliest: Option<i64>) -> i64 {
        match earliest {
            Some(earliest) => self.start_ts_us.unwrap_or(earliest).max(earliest),
            None => self.start_ts_us.unwrap_or(self.end_ts_us),
        }
    }
}

#[derive(Clone, Debug)]
pub struct StrategyPnlRequest {
    pub source_id: String,
    pub strategy_name: String,
    pub start_ts_us: i64,
    pub end_ts_us: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyPnlRowKind {
    WindowStart,
    Fill,
    WindowEnd,
}

impl StrategyPnlRowKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WindowStart => "window_start",
            Self::Fill => "fill",
            Self::WindowEnd => "window_end",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StrategyPnlRow {
    pub execution_source_id: Option<String>,
    pub row_kind: StrategyPnlRowKind,
    pub ts_us: i64,
    pub record_key: Option<String>,
    pub symbol: Option<String>,
    pub venue: Option<String>,
    #[serde(flatten)]
    pub totals: NavTotals,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StrategyPnlReport {
    pub valuation: &'static str,
    pub source_id: String,
    pub account: String,
    pub strategy_name: String,
    pub start_ts_us: i64,
    pub end_ts_us: i64,
    pub rows: Vec<StrategyPnlRow>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum Side {
    Buy,
    Sell,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum LiquidityRole {
    Maker,
    Taker,
    Unknown,
    InternalCross,
}

type LiquidityOrderKey = (CompactString, i16, i64);
type LiquidityByOrder = im::OrdMap<LiquidityOrderKey, LiquidityRole>;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PreparedFill {
    event: Arc<NavEvent>,
    side: Side,
    liquidity: LiquidityRole,
    initial_position_close: bool,
}

impl PreparedFill {
    /// Apply the same verified ownership to every raw fill, including rows
    /// reloaded from Exec after they leave the in-memory FIFO window.
    fn prepare(
        source: &SourceConfig,
        event: &Arc<NavEvent>,
        roles: &LiquidityByOrder,
    ) -> Result<Option<Self>> {
        let Some(side) = validated_fill_side(source, event)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            event: attribution::project(source, event)?,
            side,
            liquidity: liquidity_role_for_event(event, roles),
            initial_position_close: false,
        }))
    }

    fn fill_ts_us(&self) -> i64 {
        fifo_ts_us(&self.event)
    }

    fn attribute_initial_position(
        &mut self,
        strategy_allocation_active: bool,
        initial_states: &BTreeMap<(String, i16), VenueState>,
    ) {
        // An account-only snapshot and its system executions own one unassigned
        // ledger. Keep that ownership stable after it reaches zero, including
        // reversals, without ever consuming a named strategy's lots.
        self.initial_position_close = !strategy_allocation_active
            && initial_states
                .contains_key(&(self.event.symbol.as_str().to_owned(), self.event.venue_code))
            && is_system_position_close(&strategy_from_from_key(&self.event.from_key_text.text()));
    }

    fn allocations(&self) -> Result<impl Iterator<Item = (String, f64)>> {
        let owners =
            paced::paced_allocations(&self.event.from_key_text.text(), self.event.amount_update)?;
        let single = owners.is_none().then(|| {
            let name = if self.initial_position_close {
                INITIAL_POSITION_STRATEGY.to_string()
            } else {
                strategy_from_from_key(&self.event.from_key_text.text())
            };
            (name, self.event.amount_update)
        });
        Ok(single.into_iter().chain(
            owners
                .into_iter()
                .flatten()
                .map(|leg| (leg.strategy, leg.quantity)),
        ))
    }
}

#[derive(Clone, Debug)]
struct PreparedSourceEvents {
    allocations: Arc<Vec<allocation::AllocationSnapshot>>,
    snapshot_ts_us: Option<i64>,
    initial_states: BTreeMap<(String, i16), VenueState>,
    initial_strategy_states: BTreeMap<(String, String, i16), VenueState>,
    initial_reference_fills: BTreeMap<(String, i16), Arc<NavEvent>>,
    strategy_allocation_active: bool,
    fill_events: im::Vector<PreparedFill>,
    cold_events: Arc<Vec<aggregate::ColdEvent>>,
    order_event_count: u64,
    ignored_at_or_before_snapshot_event_count: u64,
    ignored_non_fill_event_count: u64,
}

fn fill_partition_point(
    fills: &im::Vector<PreparedFill>,
    mut predicate: impl FnMut(&PreparedFill) -> bool,
) -> usize {
    let (mut low, mut high) = (0, fills.len());
    while low < high {
        let mid = low + (high - low) / 2;
        if predicate(&fills[mid]) {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    low
}

struct TimelineSourceEvents<'a> {
    id: &'a str,
    snapshot: Option<i64>,
    fills: im::Vector<PreparedFill>,
    aggregate: Option<&'a crate::manager_db::ManagerDb>,
    window: std::ops::Range<i64>,
    ends: &'a [i64],
    cold: &'a [aggregate::ColdEvent],
}

impl TimelineSourceEvents<'_> {
    fn events(&self, source_index: usize) -> impl Iterator<Item = TimelineEvent<'_>> {
        // Prepared fills are strictly after the snapshot and already FIFO-ordered.
        let snapshot = self.snapshot.map(|ts_us| TimelineEvent::Snapshot {
            source_index,
            source_id: self.id,
            ts_us,
        });
        let mut fills = self.fills.iter().peekable();
        let cold = self.cold.iter().map(move |event| match event {
            aggregate::ColdEvent::Fill(fill) => TimelineEvent::Fill {
                source_index,
                source_id: self.id,
                fill,
            },
            aggregate::ColdEvent::Closing(ts_us, bucket) => TimelineEvent::Closing {
                source_index,
                source_id: self.id,
                ts_us: *ts_us,
                bucket,
            },
        });
        snapshot
            .into_iter()
            .chain(cold)
            .chain(std::iter::from_fn(move || {
                let fill = fills.next()?;
                if let Some(db) = self.aggregate {
                    use crate::agg_trade::BUCKET_US;
                    let ts = fill.fill_ts_us();
                    let open = ts.div_euclid(BUCKET_US) * BUCKET_US;
                    let close = open.saturating_add(BUCKET_US);
                    // Exact grid fills precede the tick. Split after an interior
                    // comparison endpoint so it sees precisely its own prefix.
                    if ts != open && self.window.contains(&open) && close <= self.window.end {
                        let before = self.ends.partition_point(|&end| end < ts);
                        let through = self
                            .ends
                            .get(before)
                            .copied()
                            .unwrap_or(i64::MAX)
                            .min(close - 1);
                        let mut batch = vec![fill];
                        while batch.len() < 4096
                            && let Some(next) = fills.next_if(|next| next.fill_ts_us() <= through)
                        {
                            batch.push(next);
                        }
                        return Some(TimelineEvent::Bucket {
                            source_index,
                            source_id: self.id,
                            batch,
                            db,
                        });
                    }
                }
                Some(TimelineEvent::Fill {
                    source_index,
                    source_id: self.id,
                    fill,
                })
            }))
    }
}

enum TimelineEvent<'a> {
    Closing {
        source_index: usize,
        source_id: &'a str,
        ts_us: i64,
        bucket: &'a aggregate::Bucket,
    },
    Bucket {
        source_index: usize,
        source_id: &'a str,
        batch: Vec<&'a PreparedFill>,
        db: &'a crate::manager_db::ManagerDb,
    },
    Snapshot {
        source_index: usize,
        source_id: &'a str,
        ts_us: i64,
    },
    Fill {
        source_index: usize,
        source_id: &'a str,
        fill: &'a PreparedFill,
    },
}

impl TimelineEvent<'_> {
    fn ts_us(&self) -> i64 {
        match self {
            Self::Bucket { batch, .. } => batch[0].fill_ts_us(),
            Self::Closing { ts_us, .. } | Self::Snapshot { ts_us, .. } => *ts_us,
            Self::Fill { fill, .. } => fill.fill_ts_us(),
        }
    }

    fn source_index(&self) -> usize {
        match self {
            Self::Closing { source_index, .. }
            | Self::Bucket { source_index, .. }
            | Self::Snapshot { source_index, .. }
            | Self::Fill { source_index, .. } => *source_index,
        }
    }

    fn source_id(&self) -> &str {
        match self {
            Self::Closing { source_id, .. }
            | Self::Bucket { source_id, .. }
            | Self::Snapshot { source_id, .. }
            | Self::Fill { source_id, .. } => source_id,
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Self::Snapshot { .. } => 0,
            Self::Closing { .. } | Self::Bucket { .. } | Self::Fill { .. } => 1,
        }
    }

    fn record_tie_breaker(&self) -> (i64, CompactString) {
        match self {
            Self::Bucket { batch, .. } => (batch[0].event.event_ts_us, batch[0].event.record_key()),
            Self::Closing { .. } | Self::Snapshot { .. } => (i64::MIN, CompactString::default()),
            Self::Fill { fill, .. } => (fill.event.event_ts_us, fill.event.record_key()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TimelineSourceState {
    allocations: Arc<Vec<allocation::AllocationSnapshot>>,
    next_allocation: usize,
    source_id: String,
    fee_rates: FeeRates,
    snapshot_ts_us: Option<i64>,
    #[serde(with = "daily::optional_map")]
    pending_initial_states: Option<BTreeMap<(String, i16), VenueState>>,
    #[serde(with = "daily::optional_map")]
    pending_initial_strategy_states: Option<BTreeMap<(String, String, i16), VenueState>>,
    #[serde(with = "daily::ordered_map")]
    states: im::OrdMap<(String, i16), VenueState>,
    #[serde(with = "daily::ordered_map")]
    strategy_states: im::OrdMap<(String, String, i16), VenueState>,
    #[serde(with = "daily::ordered_map")]
    latest_marks: im::OrdMap<(String, i16), f64>,
    strategy_allocation_active: bool,
}

#[derive(Clone, Debug)]
struct FifoCheckpoint {
    ts_us: i64,
    next_fill: usize,
    state: TimelineSourceState,
}

#[derive(Clone, Debug)]
struct CachedTimelineSource {
    prepared: PreparedSourceEvents,
    checkpoints: Vec<Arc<FifoCheckpoint>>,
    symbols: BTreeMap<String, i64>,
    strategies: BTreeMap<String, i64>,
    report: SourceNavReport,
    end_state: TimelineSourceState,
    next_checkpoint: Option<i64>,
    replayed_fills: usize,
    retained_from_us: Option<i64>,
}

fn initial_timeline_state(
    source: &SourceConfig,
    prepared: &PreparedSourceEvents,
) -> Result<TimelineSourceState> {
    Ok(TimelineSourceState {
        allocations: prepared.allocations.clone(),
        next_allocation: 0,
        source_id: source.id.clone(),
        fee_rates: source.nav_fee_rates()?,
        snapshot_ts_us: prepared.snapshot_ts_us,
        pending_initial_states: prepared
            .snapshot_ts_us
            .map(|_| prepared.initial_states.clone()),
        pending_initial_strategy_states: prepared
            .snapshot_ts_us
            .map(|_| prepared.initial_strategy_states.clone()),
        states: im::OrdMap::new(),
        strategy_states: im::OrdMap::new(),
        latest_marks: im::OrdMap::new(),
        strategy_allocation_active: prepared.strategy_allocation_active,
    })
}

impl CachedTimelineSource {
    fn build(
        source: &SourceConfig,
        prepared: PreparedSourceEvents,
        initial_position_count: usize,
    ) -> Result<Self> {
        let state = initial_timeline_state(source, &prepared)?;
        let anchor = prepared
            .snapshot_ts_us
            .or_else(|| prepared.fill_events.front().map(|fill| fill.fill_ts_us()));
        let next_checkpoint = anchor.map(next_checkpoint_after);
        Self::replay(
            source,
            prepared,
            initial_position_count,
            0,
            state,
            Vec::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            next_checkpoint,
            None,
        )
    }

    fn refresh(
        &self,
        source: &SourceConfig,
        history: &NavSourceHistory,
        initial_position_count: usize,
        checkpoint_floor: Option<i64>,
        recovery: Option<Arc<FifoCheckpoint>>,
    ) -> Result<Option<Self>> {
        let Some(change) = &history.change else {
            return Ok(None);
        };
        if self.prepared.allocations.last().is_some_and(|a| {
            change
                .events
                .iter()
                .any(|e| fifo_ts_us(e) <= a.snapshot_ts_us)
        }) {
            return Ok(None);
        }
        let mut prepared = self.prepared.clone();
        let mut added = Vec::new();
        for event in &change.events {
            prepared.order_event_count += 1;
            if prepared
                .snapshot_ts_us
                .is_some_and(|ts| fifo_ts_us(event) <= ts)
            {
                prepared.ignored_at_or_before_snapshot_event_count += 1;
            } else if let Some(mut fill) =
                PreparedFill::prepare(source, event, &history.liquidity_by_order)?
            {
                fill.attribute_initial_position(
                    prepared.strategy_allocation_active,
                    &prepared.initial_states,
                );
                added.push(fill);
            } else {
                prepared.ignored_non_fill_event_count += 1;
            }
        }
        added.sort_by(fill_order);
        let old_len = prepared.fill_events.len();
        let earliest_added = added.first().map(|fill| fill.fill_ts_us());
        // A newly discovered first reference fill can change the immutable
        // snapshot's valuation basis. Rebuild that source rather than reuse it.
        if added.iter().any(|fill| {
            prepared
                .initial_reference_fills
                .get(&(fill.event.symbol.as_str().to_owned(), fill.event.venue_code))
                .is_some_and(|reference| {
                    (
                        fill.fill_ts_us(),
                        fill.event.event_ts_us,
                        fill.event.record_key(),
                    ) < (
                        fifo_ts_us(reference),
                        reference.event_ts_us,
                        reference.record_key(),
                    )
                })
        }) {
            return Ok(None);
        }
        let first_changed_ts = earliest_added
            .into_iter()
            .chain(change.earliest_liquidity_fill_ts_us)
            .min();
        if self
            .retained_from_us
            .is_some_and(|bound| first_changed_ts.is_some_and(|ts| ts < bound))
        {
            return Ok(None);
        }
        let mut checkpoints = self.checkpoints.clone();
        let replay_from_disk = recovery.is_some() && first_changed_ts.is_some();
        if let Some(cp) = recovery {
            checkpoints.insert(0, cp);
        }
        let append_only = !replay_from_disk
            && change.earliest_liquidity_fill_ts_us.is_none()
            && added.first().is_none_or(|first| {
                prepared
                    .fill_events
                    .last()
                    .is_none_or(|last| fill_order(last, first) != Ordering::Greater)
            });
        if append_only {
            for fill in added {
                prepared.fill_events.push_back(fill);
            }
            // An initially empty source anchors the schedule at its first fill.
            let next_checkpoint = self.next_checkpoint.or_else(|| {
                prepared
                    .fill_events
                    .front()
                    .map(|fill| next_checkpoint_after(fill.fill_ts_us()))
            });
            return Self::replay(
                source,
                prepared,
                initial_position_count,
                old_len,
                self.end_state.clone(),
                checkpoints,
                self.symbols.clone(),
                self.strategies.clone(),
                next_checkpoint.max(checkpoint_floor),
                None,
            )
            .map(Some);
        }
        let Some(first_changed_ts) = first_changed_ts else {
            return Ok(None);
        };
        let prefix_len = fill_partition_point(&prepared.fill_events, |fill| {
            fill.fill_ts_us() < first_changed_ts
        });
        let mut tail = prepared
            .fill_events
            .skip(prefix_len)
            .into_iter()
            .collect::<Vec<_>>();
        if change.earliest_liquidity_fill_ts_us.is_some() {
            for fill in &mut tail {
                if fill.event.fill_liquidity.is_none()
                    && let Some(role) = change.liquidity_changes.get(&fill.event.liquidity_key())
                {
                    Arc::make_mut(&mut fill.event).report_liquidity = Some(joined_role(*role));
                }
                fill.liquidity = liquidity_role_for_event(&fill.event, &history.liquidity_by_order);
            }
        }
        tail.extend(added);
        tail.sort_by(fill_order);
        prepared.fill_events.truncate(prefix_len);
        for fill in tail {
            prepared.fill_events.push_back(fill);
        }
        checkpoints.truncate(checkpoints.partition_point(|cp| cp.ts_us <= first_changed_ts));
        if let Some(cp) = checkpoints.last().cloned() {
            let first_fill = cp.next_fill;
            let symbols = self
                .symbols
                .iter()
                .filter(|(_, ts)| **ts < cp.ts_us)
                .map(|(key, ts)| (key.clone(), *ts))
                .collect();
            let strategies = self
                .strategies
                .iter()
                .filter(|(_, ts)| **ts < cp.ts_us)
                .map(|(key, ts)| (key.clone(), *ts))
                .collect();
            Self::replay(
                source,
                prepared,
                initial_position_count,
                first_fill,
                cp.state.clone(),
                checkpoints,
                symbols,
                strategies,
                Some(next_checkpoint_after(cp.ts_us)).max(checkpoint_floor),
                None,
            )
            .map(Some)
        } else if self.retained_from_us.is_none() {
            Self::build(source, prepared, initial_position_count).map(Some)
        } else {
            Ok(None)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn replay(
        source: &SourceConfig,
        prepared: PreparedSourceEvents,
        initial_position_count: usize,
        first_fill: usize,
        mut state: TimelineSourceState,
        mut checkpoints: Vec<Arc<FifoCheckpoint>>,
        mut symbols: BTreeMap<String, i64>,
        mut strategies: BTreeMap<String, i64>,
        mut next_checkpoint: Option<i64>,
        through: Option<i64>,
    ) -> Result<Self> {
        for a in prepared.allocations.iter() {
            for p in &a.positions {
                symbols
                    .entry(p.symbol.clone())
                    .and_modify(|ts| *ts = (*ts).min(a.snapshot_ts_us))
                    .or_insert(a.snapshot_ts_us);
                strategies
                    .entry(p.strategy.clone())
                    .and_modify(|ts| *ts = (*ts).min(a.snapshot_ts_us))
                    .or_insert(a.snapshot_ts_us);
            }
        }
        let replayed_fills = prepared.fill_events.len() - first_fill;
        // im::Vector's iterator advances linearly through a skipped prefix.
        // Seek directly to the changed suffix and walk contiguous chunks.
        let mut fills = prepared.fill_events.focus();
        for index in first_fill..fills.len() {
            let fill = fills.index(index);
            symbols
                .entry(fill.event.symbol.as_str().to_owned())
                // Corrections are indexed before fills. An older fill must
                // still establish historical visibility before that repair.
                .and_modify(|ts| *ts = (*ts).min(fill.fill_ts_us()))
                .or_insert(fill.fill_ts_us());
            for (strategy, _) in fill.allocations()? {
                strategies
                    .entry(
                        if prepared.strategy_allocation_active
                            && is_system_position_close(&strategy)
                        {
                            UNALLOCATED_STRATEGY.to_string()
                        } else {
                            strategy
                        },
                    )
                    .and_modify(|ts| *ts = (*ts).min(fill.fill_ts_us()))
                    .or_insert(fill.fill_ts_us());
            }
            if next_checkpoint.is_some_and(|ts| ts <= fill.fill_ts_us()) {
                let ts = checkpoint_start(fill.fill_ts_us());
                state.activate_snapshot_at(ts);
                checkpoints.push(Arc::new(FifoCheckpoint {
                    ts_us: ts,
                    next_fill: index,
                    state: state.clone(),
                }));
                next_checkpoint = Some(ts.saturating_add(CHECKPOINT_US));
            }
            state.apply_fill(fill)?;
        }
        state.activate_snapshot_at(through.unwrap_or(i64::MAX));
        state.advance_allocations(through.unwrap_or(i64::MAX), through.is_none())?;
        let mut symbol_builders = BTreeMap::<String, SymbolReportBuilder>::new();
        for ((symbol, _), venue) in &state.states {
            symbol_builders
                .entry(symbol.clone())
                .or_default()
                .push(venue.report(None));
        }
        let report_symbols = symbol_builders
            .into_iter()
            .map(|(symbol, builder)| builder.finish(symbol))
            .collect::<Vec<_>>();
        let mut totals = NavTotals::default();
        for symbol in &report_symbols {
            totals.add(symbol.totals);
        }
        let report = SourceNavReport {
            source_id: source.id.clone(),
            account: source.display_name().to_string(),
            configured_venue: source.venue.clone(),
            estimated_fee_rate: Some(state.fee_rates.taker),
            maker_fee_rate: Some(state.fee_rates.maker),
            taker_fee_rate: Some(state.fee_rates.taker),
            quote_fee_rates: state.fee_rates.by_quote.clone(),
            initial_position_snapshot_ts_us: prepared.snapshot_ts_us,
            initial_position_count,
            order_event_count: prepared.order_event_count,
            ignored_at_or_before_snapshot_event_count: prepared
                .ignored_at_or_before_snapshot_event_count,
            ignored_non_fill_event_count: prepared.ignored_non_fill_event_count,
            first_fill_ts_us: prepared.fill_events.front().map(|fill| fill.fill_ts_us()),
            last_fill_ts_us: prepared.fill_events.last().map(|fill| fill.fill_ts_us()),
            totals: totals.cleaned(),
            symbols: report_symbols,
            execution_sources: Vec::new(),
        };
        Ok(Self {
            prepared,
            checkpoints,
            symbols,
            strategies,
            report,
            end_state: state,
            next_checkpoint,
            replayed_fills,
            retained_from_us: None,
        })
    }
}

const CHECKPOINT_US: i64 = crate::funding_daily::DAY_US / 4;

fn checkpoint_start(ts: i64) -> i64 {
    let midnight = crate::funding_daily::day_start(ts);
    midnight + (ts - midnight) / CHECKPOINT_US * CHECKPOINT_US
}

fn next_checkpoint_after(ts: i64) -> i64 {
    checkpoint_start(ts).saturating_add(CHECKPOINT_US)
}

fn fill_order(left: &PreparedFill, right: &PreparedFill) -> Ordering {
    left.fill_ts_us()
        .cmp(&right.fill_ts_us())
        .then_with(|| left.event.event_ts_us.cmp(&right.event.event_ts_us))
        .then_with(|| left.event.cmp_record_key(&right.event))
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct TimelineSourceInputs {
    #[serde(skip_serializing_if = "Option::is_none")]
    attribution: Option<String>,
    allocations: Arc<Vec<allocation::AllocationSnapshot>>,
    snapshot: Option<PositionSnapshot>,
    strategy: Option<StrategyPositionSnapshot>,
    fees: FeeRates,
    account: String,
    venue: String,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct TimelineCacheKey {
    start: Option<i64>,
    end: i64,
    sources: Vec<String>,
    symbols: Vec<String>,
    max_points: usize,
    tick_interval_us: Option<i64>,
    strategy_allocation: bool,
    minute_marks_revision: Option<u64>,
    alignment_ends: Vec<i64>,
    alignment_marks_revision: Option<u64>,
}

/// One immutable dashboard generation. Fee/snapshot/history refreshes replace
/// the entire object atomically, sharing unchanged checkpoints and results.
#[derive(Debug)]
pub struct NavTimelineCache {
    config: AppConfig,
    snapshots: Arc<SourcePositionSnapshots>,
    strategy_snapshots: Arc<SourceStrategyPositionSnapshots>,
    histories: Arc<NavSourceHistories>,
    sources: BTreeMap<(String, bool), Arc<CachedTimelineSource>>,
    inputs: BTreeMap<(String, bool), TimelineSourceInputs>,
    results: Arc<crate::analysis::QueryCache<TimelineCacheKey, NavTimelineReport>>,
    mark_plans: Arc<crate::analysis::QueryCache<TimelineCacheKey, minute_marks::MarkPlan>>,
    pending_priced: minute_marks::PendingPricedQueries,
    aggregate_store: Option<Arc<daily::DailyFifoStore>>,
    daily: Option<Arc<daily::DailyFifoStore>>,
    funding_fingerprints: BTreeMap<String, Arc<BTreeMap<i64, String>>>,
    funding_prefixes: BTreeMap<String, Arc<funding_estimate::DailyPrefixes>>,
}

impl NavTimelineCache {
    pub fn build(
        config: AppConfig,
        snapshots: Arc<SourcePositionSnapshots>,
        strategy_snapshots: Arc<SourceStrategyPositionSnapshots>,
        histories: Arc<NavSourceHistories>,
    ) -> Result<Self> {
        Self::refresh(config, snapshots, strategy_snapshots, histories, None)
    }

    pub fn refresh(
        config: AppConfig,
        snapshots: Arc<SourcePositionSnapshots>,
        strategy_snapshots: Arc<SourceStrategyPositionSnapshots>,
        histories: Arc<NavSourceHistories>,
        previous: Option<&Self>,
    ) -> Result<Self> {
        Self::refresh_inner(
            config,
            snapshots,
            strategy_snapshots,
            histories,
            previous,
            None,
        )
    }

    fn refresh_inner(
        config: AppConfig,
        snapshots: Arc<SourcePositionSnapshots>,
        strategy_snapshots: Arc<SourceStrategyPositionSnapshots>,
        histories: Arc<NavSourceHistories>,
        previous: Option<&Self>,
        recent: Option<daily::RecentCheckpoints<'_>>,
    ) -> Result<Self> {
        let mut work = Vec::new();
        for source in config.sources.iter().filter(|source| source.enabled) {
            work.push((source, false));
            if strategy_snapshots.get(&source.id).is_some_and(|strategy| {
                snapshots
                    .get(&source.id)
                    .is_none_or(|snapshot| strategy.snapshot_ts_us >= snapshot.snapshot_ts_us)
            }) {
                work.push((source, true));
            }
        }
        let built = crate::analysis::run(|| {
            work.par_iter()
                .map(|(source, allocation)| {
                    let history = histories
                        .get(&source.id)
                        .with_context(|| format!("missing NAV history for {}", source.id))?;
                    let strategy = allocation
                        .then(|| strategy_snapshots.get(&source.id))
                        .flatten();
                    let key = (source.id.clone(), *allocation);
                    let inputs = TimelineSourceInputs {
                        attribution: attribution::fingerprint(source),
                        allocations: history.allocations.clone(),
                        snapshot: snapshots.get(&source.id).cloned(),
                        strategy: strategy.cloned(),
                        fees: source.nav_fee_rates()?,
                        account: source.display_name().to_string(),
                        venue: source.venue.clone(),
                    };
                    let initial_position_count =
                        effective_position_snapshot(snapshots.get(&source.id), strategy)?
                            .map_or(0, |snapshot| snapshot.positions.len());
                    if let Some(previous) = previous
                        && previous.inputs.get(&key) == Some(&inputs)
                        && let Some(old) = previous.sources.get(&key)
                        && let Some(old_history) = previous.histories.get(&source.id)
                    {
                        let unchanged = Arc::ptr_eq(&histories, &previous.histories)
                            || (history.revision != 0 && history.revision == old_history.revision);
                        if unchanged {
                            return Ok((key, old.clone(), inputs));
                        }
                        if history.change.as_ref().is_some_and(|change| {
                            change.previous_revision == old_history.revision
                                && (old_history.revision != 0 || old_history.events.is_empty())
                        }) && let Some(mut updated) = old.refresh(
                            source,
                            history,
                            initial_position_count,
                            recent.map(|r| r.oldest),
                            recent
                                .and_then(|r| r.recovery)
                                .map(|entry| entry.checkpoint(old, *allocation)),
                        )? {
                            updated.preserve_fill_range(old);
                            tracing::debug!(
                                source_id = source.id,
                                replayed_fills = updated.replayed_fills,
                                total_fills = updated.prepared.fill_events.len(),
                                "updated NAV FIFO tail"
                            );
                            return Ok((key, Arc::new(updated), inputs));
                        }
                    }
                    let complete;
                    let history = if history.retained_from_us.is_some() {
                        if recent.is_some() {
                            return Err(daily::FullHistoryRequired.into());
                        }
                        complete = daily::load_history_for(source, history, None, None)?;
                        &NavSourceHistory {
                            allocations: history.allocations.clone(),
                            ..complete
                        }
                    } else {
                        history
                    };
                    let prepared = prepare_source_events(
                        source,
                        history.events.clone(),
                        snapshots.get(&source.id),
                        strategy,
                        &history.liquidity_by_order,
                        &history.allocations,
                    )?;
                    Ok((
                        key,
                        Arc::new(CachedTimelineSource::build(
                            source,
                            prepared,
                            initial_position_count,
                        )?),
                        inputs,
                    ))
                })
                .collect::<Result<Vec<_>>>()
        })?;
        let mut sources = BTreeMap::new();
        let mut inputs = BTreeMap::new();
        for (key, source, input) in built {
            sources.insert(key.clone(), source);
            inputs.insert(key, input);
        }
        for source in config.sources.iter().filter(|source| source.enabled) {
            if !sources.contains_key(&(source.id.clone(), true)) {
                sources.insert(
                    (source.id.clone(), true),
                    sources[&(source.id.clone(), false)].clone(),
                );
                inputs.insert(
                    (source.id.clone(), true),
                    inputs[&(source.id.clone(), false)].clone(),
                );
            }
        }
        let results = previous
            .filter(|previous| {
                previous.sources.len() == sources.len()
                    && sources.iter().all(|(key, source)| {
                        previous
                            .sources
                            .get(key)
                            .is_some_and(|old| Arc::ptr_eq(old, source))
                    })
            })
            .map_or_else(
                || Arc::new(crate::analysis::QueryCache::new(16)),
                |previous| previous.results.clone(),
            );
        let mark_plans = previous
            .filter(|old| Arc::ptr_eq(&old.results, &results))
            .map_or_else(
                || Arc::new(crate::analysis::QueryCache::new(16)),
                |old| old.mark_plans.clone(),
            );
        Ok(Self {
            config,
            snapshots,
            strategy_snapshots,
            histories,
            sources,
            inputs,
            results,
            mark_plans,
            pending_priced: Default::default(),
            aggregate_store: None,
            daily: None,
            funding_fingerprints: BTreeMap::new(),
            funding_prefixes: BTreeMap::new(),
        })
    }

    pub fn dashboard_report(&self) -> NavReport {
        aggregate_source_reports(
            self.config
                .sources
                .iter()
                .filter(|source| source.enabled)
                .map(|source| self.sources[&(source.id.clone(), true)].report.clone())
                .collect(),
        )
    }

    /// Current account and named-strategy FIFO quantities of every enabled
    /// source, for the monitor's Manager-vs-Exec ledger comparison. Uses the
    /// same strategy-allocation generation as the dashboard. Inverse-contract
    /// venues are omitted because their FIFO is kept in quote face value.
    pub fn ledger_positions(&self) -> BTreeMap<String, crate::manager_ledger::ManagerSourceLedger> {
        self.config
            .sources
            .iter()
            .filter(|source| source.enabled)
            .filter_map(|source| {
                let cached = self.sources.get(&(source.id.clone(), true))?;
                let comparable = cached.prepared.strategy_allocation_active
                    || cached.prepared.snapshot_ts_us.is_none();
                Some((
                    source.id.clone(),
                    ledger_positions_from_state(&cached.end_state, comparable),
                ))
            })
            .collect()
    }

    /// Strategy exports use the same resolved fees, anchors and fills as this
    /// dashboard generation, including catalog-only fee settings.
    pub fn rebuild_strategy_pnl(&self, request: StrategyPnlRequest) -> Result<StrategyPnlReport> {
        self.strategy_with_prices(request, None)
    }

    /// Use the same source-specific anchor and allocation mode as the requested NAV.
    pub fn start_ts_us(
        &self,
        source_id: &str,
        end_ts_us: i64,
        strategy_allocation: bool,
    ) -> Option<i64> {
        let source = self
            .sources
            .get(&(source_id.to_owned(), strategy_allocation))?;
        source
            .prepared
            .snapshot_ts_us
            .filter(|ts| *ts <= end_ts_us)
            .or_else(|| source.report.first_fill_ts_us.filter(|ts| *ts <= end_ts_us))
    }

    pub(crate) fn resolve_timeline_window(
        &self,
        request: &NavTimelineRequest,
        allocation: bool,
    ) -> Result<(i64, Vec<String>)> {
        let sources = select_sources(&self.config, &request.selected_source_ids)?;
        let earliest = sources
            .iter()
            .filter_map(|s| self.start_ts_us(&s.id, request.end_ts_us, allocation))
            .min();
        Ok((
            request.resolved_start_ts_us(earliest),
            sources.into_iter().map(|s| s.id.clone()).collect(),
        ))
    }

    pub fn rebuild(
        &self,
        request: NavTimelineRequest,
        strategy_allocation: bool,
    ) -> Result<Arc<NavTimelineReport>> {
        self.rebuild_with_prices(request, strategy_allocation, None)
    }

    fn rebuild_with_prices(
        &self,
        request: NavTimelineRequest,
        strategy_allocation: bool,
        prices: Option<&MinuteMarks>,
    ) -> Result<Arc<NavTimelineReport>> {
        self.rebuild_timeline(request, strategy_allocation, prices, None)
    }

    fn rebuild_timeline(
        &self,
        mut request: NavTimelineRequest,
        strategy_allocation: bool,
        prices: Option<&MinuteMarks>,
        alignment: Option<minute_marks::Alignment<'_>>,
    ) -> Result<Arc<NavTimelineReport>> {
        request.selected_source_ids.sort();
        request.selected_source_ids.dedup();
        request.selected_symbols.sort();
        request.selected_symbols.dedup();
        let key = TimelineCacheKey {
            start: request.start_ts_us,
            end: request.end_ts_us,
            sources: request.selected_source_ids.clone(),
            symbols: request.selected_symbols.clone(),
            max_points: request.max_points,
            tick_interval_us: request.tick_interval_us,
            strategy_allocation,
            minute_marks_revision: prices.and_then(MinuteMarks::revision),
            alignment_ends: alignment.map_or_else(Vec::new, |a| a.ends.to_vec()),
            alignment_marks_revision: alignment.and_then(|a| a.marks.revision()),
        };
        let recent = self.daily.is_none() || request_cacheable(&key);
        let compute = || {
            if self.needs_history(&request.selected_source_ids, request.start_ts_us) {
                let _budget = daily::replay_lock();
                return self
                    .restore_timeline(
                        &request,
                        strategy_allocation,
                        alignment.map_or(&[], |a| a.ends),
                    )?
                    .compute_timeline(request, strategy_allocation, prices, false, alignment);
            }
            self.compute_timeline(
                request,
                strategy_allocation,
                prices,
                self.daily.is_some() && recent,
                alignment,
            )
        };
        if prices.is_some_and(MinuteMarks::collecting) {
            compute().map(Arc::new)
        } else {
            let alignment_count = key.alignment_ends.len();
            self.results.get_or_compute_if(key, compute, |report| {
                recent && report.aligned_cta_summaries.len() == alignment_count
            })
        }
    }
    fn compute_timeline(
        &self,
        request: NavTimelineRequest,
        strategy_allocation: bool,
        prices: Option<&MinuteMarks>,
        recent: bool,
        alignment: Option<minute_marks::Alignment<'_>>,
    ) -> Result<NavTimelineReport> {
        let compute = || {
            let snapshots = self
                .snapshots
                .iter()
                .filter(|(id, _)| {
                    request.selected_source_ids.is_empty()
                        || request.selected_source_ids.contains(id)
                })
                .map(|(id, value)| (id.clone(), value.clone()))
                .collect();
            let strategies = if strategy_allocation {
                self.strategy_snapshots
                    .iter()
                    .filter(|(id, _)| {
                        request.selected_source_ids.is_empty()
                            || request.selected_source_ids.contains(id)
                    })
                    .map(|(id, value)| (id.clone(), value.clone()))
                    .collect()
            } else {
                BTreeMap::new()
            };
            rebuild_nav_timeline_with_cache(
                &self.config,
                request,
                &snapshots,
                &strategies,
                &self.histories,
                Some((self, strategy_allocation)),
                prices,
                alignment,
            )
        };
        if recent {
            crate::analysis::run_recent_nav(compute)
        } else {
            crate::analysis::run(compute)
        }
    }
}

fn request_cacheable(key: &TimelineCacheKey) -> bool {
    let now = crate::kline::now_us();
    key.start.is_some_and(|start| {
        start >= crate::funding_daily::day_start(now - daily::RECENT_QUERY_US)
            && key.end >= start
            && key.end - start <= daily::RECENT_QUERY_US
    })
}

impl TimelineSourceState {
    fn activate_snapshot_at(&mut self, ts_us: i64) {
        if self
            .snapshot_ts_us
            .is_some_and(|snapshot_ts| snapshot_ts <= ts_us)
            && let Some(initial_states) = self.pending_initial_states.take()
        {
            self.latest_marks.extend(
                initial_states
                    .iter()
                    .map(|(key, state)| (key.clone(), state.latest_fill_price)),
            );
            self.states = initial_states.into_iter().collect();
        }
        if self
            .snapshot_ts_us
            .is_some_and(|snapshot_ts| snapshot_ts <= ts_us)
            && let Some(initial_states) = self.pending_initial_strategy_states.take()
        {
            self.strategy_states = initial_states.into_iter().collect();
        }
    }

    fn apply_fill(&mut self, fill: &PreparedFill) -> Result<()> {
        let ts = fill.fill_ts_us();
        self.advance_allocations(ts, false)?;
        self.activate_snapshot_at(ts);
        let key = (fill.event.symbol.as_str().to_owned(), fill.event.venue_code);
        let state = self
            .states
            .entry(key.clone())
            .or_insert_with(|| VenueState::new(&fill.event));
        state
            .apply_fill(
                &fill.event,
                fill.event.amount_update,
                fill.side,
                &self.fee_rates,
                fill.liquidity,
                ts,
            )
            .with_context(|| {
                format!(
                    "failed to apply source {} record {}",
                    self.source_id,
                    fill.event.record_key()
                )
            })?;

        for (strategy, quantity) in fill.allocations()? {
            if self.strategy_allocation_active && is_system_position_close(&strategy) {
                continue;
            }
            let strategy_key = (
                strategy,
                fill.event.symbol.as_str().to_owned(),
                fill.event.venue_code,
            );
            let strategy_state = self
                .strategy_states
                .entry(strategy_key)
                .or_insert_with(|| VenueState::new(&fill.event));
            strategy_state
                .apply_fill(
                    &fill.event,
                    quantity,
                    fill.side,
                    &self.fee_rates,
                    fill.liquidity,
                    ts,
                )
                .with_context(|| {
                    format!(
                        "failed to apply strategy attribution for source {} record {}",
                        self.source_id,
                        fill.event.record_key()
                    )
                })?;
        }
        self.latest_marks.insert(key, fill.event.price);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Lot {
    entry_price: f64,
    quantity: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct QuantityFifo {
    longs: im::Vector<Lot>,
    shorts: im::Vector<Lot>,
    realized_pnl: f64,
    // Inverse contracts conserve USD face value; fill-time base quantities
    // change with price and cannot be matched directly against each other.
    inverse: bool,
}

impl QuantityFifo {
    fn apply_fill(&mut self, side: Side, price: f64, quantity: f64) {
        let quantity = if self.inverse {
            quantity * price
        } else {
            quantity
        };
        let (realized_pnl, remaining_quantity) = match side {
            Side::Buy => close_fifo(&mut self.shorts, price, quantity, -1.0, self.inverse),
            Side::Sell => close_fifo(&mut self.longs, price, quantity, 1.0, self.inverse),
        };
        if remaining_quantity > if self.inverse { 1e-10 } else { 0.0 } {
            let lot = Lot {
                entry_price: price,
                quantity: remaining_quantity,
            };
            match side {
                Side::Buy => self.longs.push_back(lot),
                Side::Sell => self.shorts.push_back(lot),
            }
        }
        self.realized_pnl += realized_pnl;
    }

    fn floating_pnl(&self, mark_price: f64) -> f64 {
        self.longs
            .iter()
            .map(|lot| {
                (mark_price - lot.entry_price) * lot.quantity
                    / if self.inverse { lot.entry_price } else { 1.0 }
            })
            .chain(self.shorts.iter().map(|lot| {
                (lot.entry_price - mark_price) * lot.quantity
                    / if self.inverse { lot.entry_price } else { 1.0 }
            }))
            .sum()
    }

    fn long_quantity(&self, mark_price: f64) -> f64 {
        self.longs.iter().map(|lot| lot.quantity).sum::<f64>()
            / if self.inverse { mark_price } else { 1.0 }
    }

    fn short_quantity(&self, mark_price: f64) -> f64 {
        self.shorts.iter().map(|lot| lot.quantity).sum::<f64>()
            / if self.inverse { mark_price } else { 1.0 }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct VenueState {
    venue_code: i16,
    venue: String,
    fifo: QuantityFifo,
    initial_quantity: f64,
    initial_reference_price: Option<f64>,
    initial_reference_price_source: Option<InitialReferencePriceSource>,
    fill_count: u64,
    volume_quote: f64,
    maker_fill_count: u64,
    maker_volume_quote: f64,
    taker_fill_count: u64,
    taker_volume_quote: f64,
    unknown_liquidity_fill_count: u64,
    unknown_liquidity_volume_quote: f64,
    estimated_fee_quote: f64,
    first_fill_ts_us: Option<i64>,
    last_fill_ts_us: Option<i64>,
    latest_fill_price: f64,
}

#[derive(Clone, Debug)]
struct FirstFillReference {
    price: f64,
    venue: String,
    event: Arc<NavEvent>,
}

impl VenueState {
    fn new(event: &NavEvent) -> Self {
        Self {
            venue_code: event.venue_code,
            venue: event.venue().into_owned(),
            fifo: QuantityFifo {
                inverse: matches!(event.venue_code, 14 | 15),
                ..Default::default()
            },
            initial_quantity: 0.0,
            initial_reference_price: None,
            initial_reference_price_source: None,
            fill_count: 0,
            volume_quote: 0.0,
            maker_fill_count: 0,
            maker_volume_quote: 0.0,
            taker_fill_count: 0,
            taker_volume_quote: 0.0,
            unknown_liquidity_fill_count: 0,
            unknown_liquidity_volume_quote: 0.0,
            estimated_fee_quote: 0.0,
            first_fill_ts_us: None,
            last_fill_ts_us: None,
            latest_fill_price: event.price,
        }
    }

    fn from_initial_position(
        venue_code: i16,
        venue: String,
        quantity: f64,
        reference_price: f64,
        reference_price_source: InitialReferencePriceSource,
    ) -> Self {
        let mut fifo = QuantityFifo {
            inverse: matches!(venue_code, 14 | 15),
            ..Default::default()
        };
        let side = if quantity > 0.0 {
            Side::Buy
        } else {
            Side::Sell
        };
        fifo.apply_fill(side, reference_price, quantity.abs());
        Self {
            venue_code,
            venue,
            fifo,
            initial_quantity: quantity,
            initial_reference_price: Some(reference_price),
            initial_reference_price_source: Some(reference_price_source),
            fill_count: 0,
            volume_quote: 0.0,
            maker_fill_count: 0,
            maker_volume_quote: 0.0,
            taker_fill_count: 0,
            taker_volume_quote: 0.0,
            unknown_liquidity_fill_count: 0,
            unknown_liquidity_volume_quote: 0.0,
            estimated_fee_quote: 0.0,
            first_fill_ts_us: None,
            last_fill_ts_us: None,
            latest_fill_price: reference_price,
        }
    }

    fn apply_fill(
        &mut self,
        event: &NavEvent,
        quantity: f64,
        side: Side,
        fee_rates: &FeeRates,
        liquidity: LiquidityRole,
        fill_ts_us: i64,
    ) -> Result<()> {
        if self.venue != event.venue() {
            bail!(
                "venue code {} changed name from {:?} to {:?}",
                self.venue_code,
                self.venue,
                event.venue()
            );
        }
        if !quantity.is_finite() || quantity <= 0.0 {
            bail!("fill quantity must be finite and positive");
        }
        let notional = event.price * quantity;
        let fee_rate = match liquidity {
            LiquidityRole::Maker => fee_rates.for_symbol(&event.symbol).0,
            LiquidityRole::Taker | LiquidityRole::Unknown => fee_rates.for_symbol(&event.symbol).1,
            LiquidityRole::InternalCross => 0.0,
        };
        let fee = notional * fee_rate;
        if !notional.is_finite() || !fee.is_finite() {
            bail!("fill notional or estimated fee overflowed");
        }

        self.fifo.apply_fill(side, event.price, quantity);
        self.fill_count = self
            .fill_count
            .checked_add(1)
            .context("fill count overflowed u64")?;
        self.volume_quote += notional;
        match liquidity {
            LiquidityRole::Maker => {
                self.maker_fill_count = self.maker_fill_count.saturating_add(1);
                self.maker_volume_quote += notional;
            }
            LiquidityRole::Taker => {
                self.taker_fill_count = self.taker_fill_count.saturating_add(1);
                self.taker_volume_quote += notional;
            }
            LiquidityRole::Unknown | LiquidityRole::InternalCross => {
                self.unknown_liquidity_fill_count =
                    self.unknown_liquidity_fill_count.saturating_add(1);
                self.unknown_liquidity_volume_quote += notional;
            }
        }
        self.estimated_fee_quote += fee;
        if !self.volume_quote.is_finite()
            || !self.maker_volume_quote.is_finite()
            || !self.taker_volume_quote.is_finite()
            || !self.unknown_liquidity_volume_quote.is_finite()
            || !self.estimated_fee_quote.is_finite()
        {
            bail!("cumulative volume or estimated fee overflowed");
        }
        self.first_fill_ts_us.get_or_insert(fill_ts_us);
        self.last_fill_ts_us = Some(fill_ts_us);
        self.latest_fill_price = event.price;
        Ok(())
    }

    fn report(&self, mark_override: Option<f64>) -> VenueNavReport {
        let (mark_price, mark_price_source) = match mark_override {
            Some(mark_price) => (mark_price, MarkPriceSource::Override),
            None if self.fill_count > 0 => (self.latest_fill_price, MarkPriceSource::LatestFill),
            None => (self.latest_fill_price, MarkPriceSource::InitialSnapshot),
        };
        let floating_pnl = self.fifo.floating_pnl(mark_price);
        let long_quantity = self.fifo.long_quantity(mark_price);
        let short_quantity = self.fifo.short_quantity(mark_price);
        let net_quantity = long_quantity - short_quantity;
        let realized_before_fee = self.fifo.realized_pnl;
        let realized_after_fee = realized_before_fee - self.estimated_fee_quote;
        let nav_before_fee = realized_before_fee + floating_pnl;
        let nav_after_fee = nav_before_fee - self.estimated_fee_quote;

        VenueNavReport {
            venue_code: self.venue_code,
            venue: self.venue.clone(),
            mark_price: clean_zero(mark_price),
            mark_price_source,
            initial_quantity: clean_zero(self.initial_quantity),
            initial_reference_price: self.initial_reference_price.map(clean_zero),
            initial_reference_price_source: self.initial_reference_price_source,
            long_quantity: clean_zero(long_quantity),
            short_quantity: clean_zero(short_quantity),
            net_quantity: clean_zero(net_quantity),
            long_position_value_quote: clean_zero(long_quantity * mark_price),
            short_position_value_quote: clean_zero(short_quantity * mark_price),
            net_position_value_quote: clean_zero(net_quantity * mark_price),
            first_fill_ts_us: self.first_fill_ts_us,
            last_fill_ts_us: self.last_fill_ts_us,
            totals: NavTotals {
                fill_count: self.fill_count,
                volume_quote: clean_zero(self.volume_quote),
                maker_fill_count: self.maker_fill_count,
                maker_volume_quote: clean_zero(self.maker_volume_quote),
                taker_fill_count: self.taker_fill_count,
                taker_volume_quote: clean_zero(self.taker_volume_quote),
                unknown_liquidity_fill_count: self.unknown_liquidity_fill_count,
                unknown_liquidity_volume_quote: clean_zero(self.unknown_liquidity_volume_quote),
                realized_pnl_before_fee_quote: clean_zero(realized_before_fee),
                estimated_trading_fee_quote: clean_zero(self.estimated_fee_quote),
                realized_pnl_after_fee_quote: clean_zero(realized_after_fee),
                floating_pnl_quote: clean_zero(floating_pnl),
                nav_change_before_fee_quote: clean_zero(nav_before_fee),
                nav_change_after_fee_quote: clean_zero(nav_after_fee),
            },
        }
    }
}

#[derive(Default)]
struct SymbolReportBuilder {
    totals: NavTotals,
    initial_net_quantity: f64,
    long_quantity: f64,
    short_quantity: f64,
    long_position_value_quote: f64,
    short_position_value_quote: f64,
    net_position_value_quote: f64,
    venues: Vec<VenueNavReport>,
}

impl SymbolReportBuilder {
    fn push(&mut self, venue: VenueNavReport) {
        self.totals.add(venue.totals);
        self.initial_net_quantity += venue.initial_quantity;
        self.long_quantity += venue.long_quantity;
        self.short_quantity += venue.short_quantity;
        self.long_position_value_quote += venue.long_position_value_quote;
        self.short_position_value_quote += venue.short_position_value_quote;
        self.net_position_value_quote += venue.net_position_value_quote;
        self.venues.push(venue);
    }

    fn finish(self, symbol: String) -> SymbolNavReport {
        SymbolNavReport {
            symbol,
            venue_count: self.venues.len(),
            initial_net_quantity: clean_zero(self.initial_net_quantity),
            long_quantity: clean_zero(self.long_quantity),
            short_quantity: clean_zero(self.short_quantity),
            net_quantity: clean_zero(self.long_quantity - self.short_quantity),
            long_position_value_quote: clean_zero(self.long_position_value_quote),
            short_position_value_quote: clean_zero(self.short_position_value_quote),
            net_position_value_quote: clean_zero(self.net_position_value_quote),
            totals: self.totals.cleaned(),
            venues: self.venues,
        }
    }
}

#[derive(Default)]
struct AggregateSymbolBuilder {
    source_count: usize,
    venue_count: usize,
    totals: NavTotals,
    initial_net_quantity: f64,
    long_quantity: f64,
    short_quantity: f64,
    long_position_value_quote: f64,
    short_position_value_quote: f64,
    net_position_value_quote: f64,
}

impl AggregateSymbolBuilder {
    fn push(&mut self, symbol: &SymbolNavReport) {
        self.source_count += 1;
        self.venue_count += symbol.venue_count;
        self.totals.add(symbol.totals);
        self.initial_net_quantity += symbol.initial_net_quantity;
        self.long_quantity += symbol.long_quantity;
        self.short_quantity += symbol.short_quantity;
        self.long_position_value_quote += symbol.long_position_value_quote;
        self.short_position_value_quote += symbol.short_position_value_quote;
        self.net_position_value_quote += symbol.net_position_value_quote;
    }

    fn finish(self, symbol: String) -> AggregateSymbolNavReport {
        AggregateSymbolNavReport {
            symbol,
            source_count: self.source_count,
            venue_count: self.venue_count,
            initial_net_quantity: clean_zero(self.initial_net_quantity),
            long_quantity: clean_zero(self.long_quantity),
            short_quantity: clean_zero(self.short_quantity),
            net_quantity: clean_zero(self.long_quantity - self.short_quantity),
            long_position_value_quote: clean_zero(self.long_position_value_quote),
            short_position_value_quote: clean_zero(self.short_position_value_quote),
            net_position_value_quote: clean_zero(self.net_position_value_quote),
            totals: self.totals.cleaned(),
        }
    }
}

impl NavTotals {
    pub(crate) fn add(&mut self, other: Self) {
        self.fill_count = self.fill_count.saturating_add(other.fill_count);
        self.volume_quote += other.volume_quote;
        self.maker_fill_count = self.maker_fill_count.saturating_add(other.maker_fill_count);
        self.maker_volume_quote += other.maker_volume_quote;
        self.taker_fill_count = self.taker_fill_count.saturating_add(other.taker_fill_count);
        self.taker_volume_quote += other.taker_volume_quote;
        self.unknown_liquidity_fill_count = self
            .unknown_liquidity_fill_count
            .saturating_add(other.unknown_liquidity_fill_count);
        self.unknown_liquidity_volume_quote += other.unknown_liquidity_volume_quote;
        self.realized_pnl_before_fee_quote += other.realized_pnl_before_fee_quote;
        self.estimated_trading_fee_quote += other.estimated_trading_fee_quote;
        self.realized_pnl_after_fee_quote += other.realized_pnl_after_fee_quote;
        self.floating_pnl_quote += other.floating_pnl_quote;
        self.nav_change_before_fee_quote += other.nav_change_before_fee_quote;
        self.nav_change_after_fee_quote += other.nav_change_after_fee_quote;
    }

    fn cleaned(mut self) -> Self {
        self.volume_quote = clean_zero(self.volume_quote);
        self.maker_volume_quote = clean_zero(self.maker_volume_quote);
        self.taker_volume_quote = clean_zero(self.taker_volume_quote);
        self.unknown_liquidity_volume_quote = clean_zero(self.unknown_liquidity_volume_quote);
        self.realized_pnl_before_fee_quote = clean_zero(self.realized_pnl_before_fee_quote);
        self.estimated_trading_fee_quote = clean_zero(self.estimated_trading_fee_quote);
        self.realized_pnl_after_fee_quote = clean_zero(self.realized_pnl_after_fee_quote);
        self.floating_pnl_quote = clean_zero(self.floating_pnl_quote);
        self.nav_change_before_fee_quote = clean_zero(self.nav_change_before_fee_quote);
        self.nav_change_after_fee_quote = clean_zero(self.nav_change_after_fee_quote);
        self
    }

    fn difference(self, baseline: Self) -> Self {
        Self {
            fill_count: self.fill_count.saturating_sub(baseline.fill_count),
            volume_quote: self.volume_quote - baseline.volume_quote,
            maker_fill_count: self
                .maker_fill_count
                .saturating_sub(baseline.maker_fill_count),
            maker_volume_quote: self.maker_volume_quote - baseline.maker_volume_quote,
            taker_fill_count: self
                .taker_fill_count
                .saturating_sub(baseline.taker_fill_count),
            taker_volume_quote: self.taker_volume_quote - baseline.taker_volume_quote,
            unknown_liquidity_fill_count: self
                .unknown_liquidity_fill_count
                .saturating_sub(baseline.unknown_liquidity_fill_count),
            unknown_liquidity_volume_quote: self.unknown_liquidity_volume_quote
                - baseline.unknown_liquidity_volume_quote,
            realized_pnl_before_fee_quote: self.realized_pnl_before_fee_quote
                - baseline.realized_pnl_before_fee_quote,
            estimated_trading_fee_quote: self.estimated_trading_fee_quote
                - baseline.estimated_trading_fee_quote,
            realized_pnl_after_fee_quote: self.realized_pnl_after_fee_quote
                - baseline.realized_pnl_after_fee_quote,
            floating_pnl_quote: self.floating_pnl_quote - baseline.floating_pnl_quote,
            nav_change_before_fee_quote: self.nav_change_before_fee_quote
                - baseline.nav_change_before_fee_quote,
            nav_change_after_fee_quote: self.nav_change_after_fee_quote
                - baseline.nav_change_after_fee_quote,
        }
        .cleaned()
    }
}

fn prepare_source_events<E: Into<Arc<NavEvent>>>(
    source: &SourceConfig,
    events: impl IntoIterator<Item = E>,
    snapshot: Option<&PositionSnapshot>,
    strategy_snapshot: Option<&StrategyPositionSnapshot>,
    liquidity_by_order: &LiquidityByOrder,
    allocations: &Arc<Vec<allocation::AllocationSnapshot>>,
) -> Result<PreparedSourceEvents> {
    if let Some(snapshot) = snapshot {
        snapshot.validate()?;
        if snapshot.source_id != source.id {
            bail!(
                "position snapshot source {} does not match configured source {}",
                snapshot.source_id,
                source.id
            );
        }
    }
    if let Some(snapshot) = strategy_snapshot {
        snapshot.validate()?;
        if snapshot.source_id != source.id {
            bail!(
                "strategy position snapshot source {} does not match configured source {}",
                snapshot.source_id,
                source.id
            );
        }
        anyhow::ensure!(
            snapshot.opening_restatement.is_none() || source.venue == "binance-futures",
            "opening account restatement requires Binance USD-M"
        );
    }

    let strategy_snapshot = strategy_snapshot.filter(|strategy_snapshot| {
        snapshot.is_none_or(|account_snapshot| {
            strategy_snapshot.snapshot_ts_us >= account_snapshot.snapshot_ts_us
        })
    });
    let effective_snapshot = match strategy_snapshot {
        Some(snapshot) => Some(snapshot.account_snapshot()?),
        None => snapshot.cloned(),
    };

    let mut events = events.into_iter().map(Into::into).collect::<Vec<_>>();
    events.sort_by(|left, right| {
        fifo_ts_us(left)
            .cmp(&fifo_ts_us(right))
            .then_with(|| left.event_ts_us.cmp(&right.event_ts_us))
            .then_with(|| left.cmp_record_key(right))
    });

    let order_event_count = u64::try_from(events.len()).context("order event count exceeds u64")?;
    let snapshot_ts_us = effective_snapshot
        .as_ref()
        .map(|value| value.snapshot_ts_us);
    let mut ignored_at_or_before_snapshot_event_count = 0_u64;
    let mut ignored_non_fill_event_count = 0_u64;
    let mut fill_events = Vec::new();
    let mut first_fill_references = BTreeMap::<(String, i16), FirstFillReference>::new();
    for event in events {
        if snapshot_ts_us.is_some_and(|snapshot_ts_us| fifo_ts_us(&event) <= snapshot_ts_us) {
            ignored_at_or_before_snapshot_event_count = ignored_at_or_before_snapshot_event_count
                .checked_add(1)
                .context("pre-snapshot event count overflowed u64")?;
            continue;
        }
        let Some(fill) = PreparedFill::prepare(source, &event, liquidity_by_order)? else {
            ignored_non_fill_event_count = ignored_non_fill_event_count
                .checked_add(1)
                .context("ignored event count overflowed u64")?;
            continue;
        };
        first_fill_references
            .entry((event.symbol.as_str().to_owned(), event.venue_code))
            .or_insert_with(|| FirstFillReference {
                price: event.price,
                venue: event.venue().into_owned(),
                event: event.clone(),
            });
        fill_events.push(fill);
    }

    let mut initial_states = BTreeMap::<(String, i16), VenueState>::new();
    for position in effective_snapshot
        .as_ref()
        .map(|value| value.positions.as_slice())
        .unwrap_or_default()
    {
        let key = (
            crate::exec_routing::target_symbol(&position.symbol, position.venue_code),
            position.venue_code,
        );
        let first_fill = first_fill_references.get(&key);
        let (reference_price, reference_price_source) = match position.reference_price {
            Some(price) => {
                validate_positive(price, "initial position reference price").with_context(
                    || {
                        format!(
                            "source {} initial position {} venue {} is invalid",
                            source.id, position.symbol, position.venue_code
                        )
                    },
                )?;
                (price, InitialReferencePriceSource::Configured)
            }
            None => {
                let first_fill = first_fill.with_context(|| {
                    format!(
                        "source {} initial position {} venue {} needs reference_price because it has no fill",
                        source.id, position.symbol, position.venue_code
                    )
                })?;
                (first_fill.price, InitialReferencePriceSource::FirstFill)
            }
        };
        let venue = first_fill
            .map(|fill| fill.venue.clone())
            .unwrap_or_else(|| venue_name(position.venue_code as u8));
        if initial_states
            .insert(
                key,
                VenueState::from_initial_position(
                    position.venue_code,
                    venue,
                    position.quantity,
                    reference_price,
                    reference_price_source,
                ),
            )
            .is_some()
        {
            bail!(
                "source {} has duplicate initial position for {} venue {}",
                source.id,
                position.symbol,
                position.venue_code
            );
        }
    }

    let initial_strategy_states = match strategy_snapshot {
        Some(snapshot) => {
            let mut states = BTreeMap::new();
            for position in &snapshot.positions {
                if position.strategy_name == UNALLOCATED_STRATEGY {
                    continue;
                }
                let key = (
                    position.strategy_name.clone(),
                    crate::exec_routing::target_symbol(&position.symbol, position.venue_code),
                    position.venue_code,
                );
                let venue = first_fill_references
                    .get(&(
                        crate::exec_routing::target_symbol(&position.symbol, position.venue_code),
                        position.venue_code,
                    ))
                    .map(|fill| fill.venue.clone())
                    .unwrap_or_else(|| venue_name(position.venue_code as u8));
                states.insert(
                    key,
                    VenueState::from_initial_position(
                        position.venue_code,
                        venue,
                        position.quantity,
                        position.reference_price,
                        InitialReferencePriceSource::Configured,
                    ),
                );
            }
            states
        }
        None => initial_states
            .iter()
            .map(|((symbol, venue_code), state)| {
                (
                    (
                        INITIAL_POSITION_STRATEGY.to_string(),
                        symbol.clone(),
                        *venue_code,
                    ),
                    state.clone(),
                )
            })
            .collect(),
    };

    for fill in &mut fill_events {
        fill.attribute_initial_position(strategy_snapshot.is_some(), &initial_states);
    }

    let allocations = allocation::resolve_with_opening(allocations, strategy_snapshot)?
        .into_iter()
        .filter(|a| snapshot_ts_us.is_none_or(|ts| a.snapshot_ts_us > ts))
        // Residual legs belong to the strategy-anchor projection. Account-only
        // queries have no corresponding opening strategy ownership to correct.
        .filter(|a| strategy_snapshot.is_some() || !a.uses_residual())
        .collect::<Vec<_>>();
    for a in &allocations {
        a.validate()?;
        anyhow::ensure!(a.source_id == source.id, "allocation source mismatch");
    }
    anyhow::ensure!(
        allocations
            .windows(2)
            .all(|w| w[0].snapshot_ts_us < w[1].snapshot_ts_us),
        "allocation timestamps must increase"
    );
    if strategy_snapshot.is_some() {
        for a in &allocations {
            let residual_markets: BTreeSet<_> = a
                .positions
                .iter()
                .filter(|p| p.strategy == UNALLOCATED_STRATEGY)
                .map(|p| (&p.symbol, p.venue_code))
                .collect();
            anyhow::ensure!(
                a.positions
                    .iter()
                    .all(|p| residual_markets.contains(&(&p.symbol, p.venue_code))),
                "strategy-anchor correction requires an explicit residual leg for every market"
            );
        }
    }
    let initial_reference_fills = initial_states
        .iter()
        .filter_map(|(key, state)| {
            (state.initial_reference_price_source == Some(InitialReferencePriceSource::FirstFill))
                .then(|| {
                    first_fill_references
                        .get(key)
                        .map(|reference| (key.clone(), reference.event.clone()))
                })
                .flatten()
        })
        .collect();
    Ok(PreparedSourceEvents {
        allocations: Arc::new(allocations),
        snapshot_ts_us,
        initial_states,
        initial_strategy_states,
        initial_reference_fills,
        strategy_allocation_active: strategy_snapshot.is_some(),
        fill_events: fill_events.into_iter().collect(),
        cold_events: Arc::default(),
        order_event_count,
        ignored_at_or_before_snapshot_event_count,
        ignored_non_fill_event_count,
    })
}

fn liquidity_role_for_event(
    event: &NavEvent,
    liquidity_by_order: &LiquidityByOrder,
) -> LiquidityRole {
    if event.order_type_code == INTERNAL_CROSS_ORDER_TYPE_CODE {
        return LiquidityRole::InternalCross;
    }
    if let Some(role) = event.fill_liquidity.or(event.report_liquidity) {
        return match role {
            crate::model::FillLiquidity::Maker => LiquidityRole::Maker,
            crate::model::FillLiquidity::Taker => LiquidityRole::Taker,
            crate::model::FillLiquidity::Unknown => LiquidityRole::Unknown,
        };
    }
    let key = event.liquidity_key();
    liquidity_by_order
        .get(&key)
        .copied()
        .unwrap_or_else(|| match event.order_type_code {
            1 => LiquidityRole::Maker,
            3 | 4 | 5 | 6 | 7 | 8 | 9 => LiquidityRole::Taker,
            _ => LiquidityRole::Unknown,
        })
}

fn merge_liquidity_event(
    roles: &mut LiquidityByOrder,
    changed: &mut BTreeSet<LiquidityOrderKey>,
    event: crate::model::TradeUpdateEvent,
) {
    if event.cumulative_filled_quantity <= 0.0 || event.client_order_id == 0 {
        return;
    }
    let key = (
        crate::exec_routing::target_symbol(&event.symbol, event.venue_code).into(),
        event.venue_code,
        event.client_order_id,
    );
    let observed = if event.is_maker {
        LiquidityRole::Maker
    } else {
        LiquidityRole::Taker
    };
    match roles.get_mut(&key) {
        Some(role) => {
            if *role != observed {
                if *role != LiquidityRole::Unknown {
                    *role = LiquidityRole::Unknown;
                    changed.insert(key.clone());
                }
            }
        }
        None => {
            roles.insert(key.clone(), observed);
            changed.insert(key);
        }
    }
}

fn load_source_history(source: &SourceConfig) -> Result<NavSourceHistory> {
    daily::load_history_window(source, None, None)
}

pub fn load_nav_source_histories(
    config: &AppConfig,
    selected_source_ids: &[String],
) -> Result<NavSourceHistories> {
    let selected = select_sources(config, selected_source_ids)?;
    let mut histories = NavSourceHistories::new();
    for source in selected {
        // An account can be registered in Manager before Exec creates its
        // persist_manager. Treat both a missing path and an empty directory as
        // an empty source; Manager must never initialize the Exec RocksDB.
        let history = if source.rocksdb_path.join("CURRENT").is_file() {
            load_source_history(source)
                .with_context(|| format!("failed to read source {} RocksDB", source.id))?
        } else {
            NavSourceHistory::default()
        };
        histories.insert(source.id.clone(), history);
    }
    Ok(histories)
}

/// Load factual fills and liquidity attributes for read-only maintenance replays.
pub fn load_nav_source_fill_histories(
    config: &AppConfig,
    selected_source_ids: &[String],
    selected_symbols: &[String],
) -> Result<NavSourceHistories> {
    select_sources(config, selected_source_ids)?
        .into_iter()
        .map(|source| {
            Ok((
                source.id.clone(),
                daily::load_fill_history(source, selected_symbols)?,
            ))
        })
        .collect()
}

/// How far behind the per-column-family checkpoint each incremental scan
/// restarts, so records committed slightly out of key order are still read.
const NAV_HISTORY_SCAN_OVERLAP_US: i64 = 300 * 1_000_000;
const NAV_HISTORY_COLUMN_FAMILIES: &[&str] = &[
    crate::model::UNIFORM_ORDERS_CF,
    TRADE_UPDATES_CF,
    TRADE_UPDATES_UNMATCHED_CF,
];

#[derive(Clone, Debug, Default)]
struct ColumnFamilyCheckpoint {
    /// Newest key timestamp observed in this column family.
    last_record_ts_us: Option<i64>,
    /// Keys already merged into the cached history, bounded to the overlap
    /// window behind `last_record_ts_us` so deduplication stays cheap.
    seen_keys: BTreeSet<Vec<u8>>,
}

impl ColumnFamilyCheckpoint {
    fn scan_start_key(&self) -> Option<Vec<u8>> {
        self.last_record_ts_us.map(|last| {
            rocks_source::format_time_key(last - NAV_HISTORY_SCAN_OVERLAP_US).into_bytes()
        })
    }
}

#[derive(Clone, Debug, Default)]
struct IncrementalSourceHistory {
    /// Contents of the RocksDB IDENTITY file this history was built from; a
    /// changed identity means the database was recreated and must be rescanned.
    db_identity: Option<Vec<u8>>,
    checkpoints: BTreeMap<String, ColumnFamilyCheckpoint>,
    history: NavSourceHistory,
    legacy_fill_times: im::OrdMap<LiquidityOrderKey, i64>,
    has_legacy_fills: bool,
    full_rebuild_required: bool,
}

/// Incremental NAV history cache. Each refresh catches up a reusable source
/// secondary and scans only records appended after the previous
/// per-column-family checkpoint, instead of rescanning full histories. The
/// cached `NavSourceHistory` uses persistent collections, so publishing the
/// refreshed snapshot is a cheap clone.
#[derive(Debug, Default)]
pub struct NavHistoryStore {
    pub(crate) daily: Option<Arc<daily::DailyFifoStore>>,
    sources: BTreeMap<String, IncrementalSourceHistory>,
}

impl NavHistoryStore {
    pub fn with_daily(store: daily::DailyFifoStore) -> Self {
        Self {
            daily: Some(Arc::new(store)),
            ..Default::default()
        }
    }
    pub fn refresh(&mut self, config: &AppConfig) -> Result<NavSourceHistories> {
        let selected_sources = select_sources(config, &[])?;
        let selected_ids = selected_sources
            .iter()
            .map(|source| source.id.clone())
            .collect::<BTreeSet<_>>();
        self.sources
            .retain(|source_id, _| selected_ids.contains(source_id));

        let mut histories = NavSourceHistories::new();
        for source in selected_sources {
            // Match load_nav_source_histories: a source without an initialized
            // RocksDB contributes an empty history, and its cache is dropped so
            // a later database starts from a clean scan.
            if !source.rocksdb_path.join("CURRENT").is_file() {
                self.sources.remove(&source.id);
                histories.insert(source.id.clone(), NavSourceHistory::default());
                continue;
            }
            let state = self.sources.entry(source.id.clone()).or_default();
            state
                .refresh_source(source)
                .with_context(|| format!("failed to read source {} RocksDB", source.id))?;
            histories.insert(source.id.clone(), state.history.clone());
        }
        Ok(histories)
    }
}

/// Fill in Maker/Taker, by record key, where a stored fill does not say.
pub fn set_missing_roles(histories: &mut NavSourceHistories, makers: &BTreeMap<i64, bool>) {
    use crate::model::FillLiquidity::{Maker, Taker, Unknown};
    for history in histories.values_mut().filter(|_| !makers.is_empty()) {
        for event in history.events.iter_mut() {
            if matches!(event.fill_liquidity, None | Some(Unknown))
                && let Some(maker) = makers.get(&event.event_ts_us)
            {
                let role = if *maker { Maker } else { Taker };
                Arc::make_mut(event).fill_liquidity = Some(role);
            }
        }
    }
}

impl IncrementalSourceHistory {
    fn refresh_source(&mut self, source: &SourceConfig) -> Result<()> {
        self.refresh_source_inner(source, true)
    }

    fn refresh_source_inner(&mut self, source: &SourceConfig, allow_full: bool) -> Result<()> {
        let path = source.rocksdb_path.as_path();
        let identity = std::fs::read(path.join("IDENTITY")).ok();
        if identity.is_some() && self.db_identity.is_some() && self.db_identity != identity {
            if !allow_full {
                self.full_rebuild_required = true;
                return Ok(());
            }
            info!(
                source_id = source.id,
                "source RocksDB identity changed; rebuilding NAV history"
            );
            *self = IncrementalSourceHistory::default();
        }

        let refresh_started = Instant::now();
        let requests = NAV_HISTORY_COLUMN_FAMILIES
            .iter()
            .map(|name| {
                let start = self
                    .checkpoints
                    .get(*name)
                    .and_then(ColumnFamilyCheckpoint::scan_start_key);
                (name.to_string(), start)
            })
            .collect::<Vec<_>>();
        let mut new_events = Vec::new();
        let mut metadata = HistoryMetadata::from_history(&self.history);
        let mut roles = self.history.liquidity_by_order.clone();

        if self.has_legacy_fills {
            for e in &self.history.events {
                if e.fill_liquidity.is_none()
                    && let Some(role) = e.report_liquidity
                {
                    roles.insert(
                        e.liquidity_key(),
                        match role {
                            crate::model::FillLiquidity::Maker => LiquidityRole::Maker,
                            crate::model::FillLiquidity::Taker => LiquidityRole::Taker,
                            crate::model::FillLiquidity::Unknown => LiquidityRole::Unknown,
                        },
                    );
                }
            }
        }
        // The retained map already indexes legacy clients. Only new clients
        // need a temporary set during this scan.
        let mut wanted = BTreeSet::new();
        let mut changed_roles = BTreeSet::new();
        let mut scanned_record_count = 0usize;
        let mut scanned = BTreeMap::<String, (BTreeSet<Vec<u8>>, Option<i64>)>::new();
        let mut historical_role = false;
        let mut unretained_role = false;
        let scan = rocks_source::visit_uniform_history(
            path,
            &requests,
            rocks_source::UniformScanOptions {
                revision: self
                    .db_identity
                    .as_ref()
                    .map(|_| self.history.source_revision),
                legacy_fills: self.has_legacy_fills,
                ..Default::default()
            },
            |cf, key, value| {
                scanned_record_count += 1;
                let ts = parse_record_key_ts(key)?;
                let (keys, last) = scanned.entry(cf.to_owned()).or_default();
                keys.insert(key.to_vec());
                *last = Some(ts);
                // Avoid retaining millions of receive keys on cold startup.
                if keys.len() > 4096 {
                    let bound = rocks_source::format_time_key(ts - NAV_HISTORY_SCAN_OVERLAP_US)
                        .into_bytes();
                    *keys = keys.split_off(&bound);
                }
                if self
                    .checkpoints
                    .get(cf)
                    .is_some_and(|cp| cp.seen_keys.contains(key))
                {
                    return Ok(false);
                }
                if cf == crate::model::UNIFORM_ORDERS_CF {
                    let event: Arc<NavEvent> = decode_uniform_order(key, value)?.into();
                    metadata.observe(&event);
                    let legacy = event.amount_update != 0.0 && event.fill_liquidity.is_none();
                    if event.amount_update != 0.0 {
                        if legacy {
                            wanted.insert(event.liquidity_key());
                        }
                        new_events.push(event);
                    }
                    return Ok(legacy);
                } else {
                    let event = decode_trade_update(key, value)?;
                    let old_report = self
                        .history
                        .retained_from_us
                        .is_some_and(|bound| event.trade_ts_us <= 0 || event.trade_ts_us < bound);
                    let client = (
                        crate::exec_routing::target_symbol(&event.symbol, event.venue_code).into(),
                        event.venue_code,
                        event.client_order_id,
                    );
                    let relevant =
                        self.legacy_fill_times.contains_key(&client) || wanted.contains(&client);
                    unretained_role |= old_report
                        && !relevant
                        && event.cumulative_filled_quantity > 0.0
                        && event.client_order_id != 0;
                    if relevant {
                        historical_role |= old_report;
                        merge_liquidity_event(&mut roles, &mut changed_roles, event);
                    }
                }
                Ok(false)
            },
        )?;
        let Some(scan) = scan else {
            if !allow_full {
                self.full_rebuild_required = true;
                return Ok(());
            }
            *self = Self::default();
            return self.refresh_source(source);
        };
        anyhow::ensure!(
            scan.heads.contains_key(crate::model::UNIFORM_ORDERS_CF),
            "missing uniform_orders"
        );
        // A late report can change fees already folded into an old daily state.
        // Rebuild that source from durable records instead of using a truncated ledger.
        historical_role |= self.history.retained_from_us.is_some_and(|bound| {
            new_events.iter().any(|e| {
                e.fill_liquidity.is_none()
                    && e.amount_update > 0.0
                    && e.create_ts_us > 0
                    && e.create_ts_us < bound
                    && changed_roles.contains(&e.liquidity_key())
            })
        });
        if unretained_role || historical_role && !changed_roles.is_empty() {
            if !allow_full {
                self.full_rebuild_required = true;
                return Ok(());
            }
            *self = Self::default();
            return self.refresh_source(source);
        }
        self.history.read_limits = scan.heads;
        self.history.source_revision = scan.revision;
        self.has_legacy_fills = scan.legacy_fills;
        metadata.attach(&mut self.history);

        new_events.sort_unstable_by(|a, b| a.cmp_record_key(b));
        for event in &mut new_events {
            if event.fill_liquidity.is_none()
                && let Some(role) = roles.get(&event.liquidity_key())
            {
                Arc::make_mut(event).report_liquidity = Some(joined_role(*role));
            }
        }
        if !changed_roles.is_empty() {
            self.history.events = self
                .history
                .events
                .iter()
                .map(|event| {
                    if event.fill_liquidity.is_none()
                        && changed_roles.contains(&event.liquidity_key())
                    {
                        let mut event = event.clone();
                        Arc::make_mut(&mut event).report_liquidity =
                            roles.get(&event.liquidity_key()).copied().map(joined_role);
                        event
                    } else {
                        event.clone()
                    }
                })
                .collect();
        }

        let earliest_liquidity_fill_ts_us = changed_roles
            .iter()
            .filter_map(|key| self.legacy_fill_times.get(key).copied())
            .min();
        if !new_events.is_empty() || !changed_roles.is_empty() {
            self.history.change = Some(Arc::new(HistoryChange {
                previous_revision: self.history.revision,
                events: new_events.clone(),
                earliest_liquidity_fill_ts_us,
                liquidity_changes: changed_roles
                    .iter()
                    .filter_map(|key| roles.get(key).map(|role| (key.clone(), *role)))
                    .collect(),
            }));
            self.history.revision = HISTORY_REVISION.fetch_add(1, AtomicOrdering::Relaxed);
        }
        self.history.liquidity_by_order = Default::default();
        let out_of_order = self
            .history
            .events
            .last()
            .zip(new_events.first())
            .is_some_and(|(last, first)| first.cmp_record_key(last).is_lt());
        let index_events = new_events.clone();
        self.history.events.extend(new_events);
        if out_of_order {
            self.history.events.sort_by(|a, b| a.cmp_record_key(b));
        }
        for event in index_events {
            if event.fill_liquidity.is_none() && event.amount_update > 0.0 {
                let ts = fifo_ts_us(&event);
                self.legacy_fill_times
                    .entry(event.liquidity_key())
                    .and_modify(|old| *old = (*old).min(ts))
                    .or_insert(ts);
            }
        }
        for (column_family, (scanned_keys, last_ts)) in scanned {
            let checkpoint = self.checkpoints.entry(column_family).or_default();
            checkpoint.seen_keys.extend(scanned_keys);
            if let Some(last_ts) = last_ts {
                checkpoint.last_record_ts_us = Some(last_ts);
                let bound = rocks_source::format_time_key(last_ts - NAV_HISTORY_SCAN_OVERLAP_US)
                    .into_bytes();
                checkpoint.seen_keys = checkpoint.seen_keys.split_off(&bound);
            }
        }
        self.history.source_identity = identity.clone();
        self.db_identity = identity;
        if self.history.checkpoint_epoch == 0 {
            self.history.checkpoint_epoch = HISTORY_REVISION.fetch_add(1, AtomicOrdering::Relaxed);
        }
        info!(
            source_id = source.id,
            scanned_record_count,
            cached_event_count = self.history.events.len(),
            refresh_ms = refresh_started.elapsed().as_millis(),
            "refreshed NAV source history"
        );
        Ok(())
    }
}

fn parse_record_key_ts(key: &[u8]) -> Result<i64> {
    let key = std::str::from_utf8(key).context("record key is not UTF-8")?;
    key.parse::<i64>()
        .with_context(|| format!("record key {key:?} is not a timestamp"))
}

pub fn estimate_source_events(
    source: &SourceConfig,
    events: impl IntoIterator<Item = UniformOrderEvent>,
    mark_overrides: &VenueMarkOverrides,
) -> Result<SourceNavReport> {
    estimate_source_events_with_snapshot(source, events, mark_overrides, None)
}

pub fn estimate_source_events_with_snapshot(
    source: &SourceConfig,
    events: impl IntoIterator<Item = UniformOrderEvent>,
    mark_overrides: &VenueMarkOverrides,
    snapshot: Option<&PositionSnapshot>,
) -> Result<SourceNavReport> {
    estimate_source_events_with_snapshot_and_liquidity(
        source,
        events,
        mark_overrides,
        snapshot,
        &LiquidityByOrder::new(),
    )
}

fn estimate_source_events_with_snapshot_and_liquidity<E: Into<Arc<NavEvent>>>(
    source: &SourceConfig,
    events: impl IntoIterator<Item = E>,
    mark_overrides: &VenueMarkOverrides,
    snapshot: Option<&PositionSnapshot>,
    liquidity_by_order: &LiquidityByOrder,
) -> Result<SourceNavReport> {
    let fee_rates = source.nav_fee_rates()?;
    for ((symbol, venue_code), mark_price) in mark_overrides {
        validate_positive(*mark_price, "mark price").with_context(|| {
            format!(
                "invalid mark override for source {} symbol {} venue {}",
                source.id, symbol, venue_code
            )
        })?;
    }

    let PreparedSourceEvents {
        snapshot_ts_us,
        initial_states: mut states,
        fill_events,
        order_event_count,
        ignored_at_or_before_snapshot_event_count,
        ignored_non_fill_event_count,
        ..
    } = prepare_source_events(
        source,
        events,
        snapshot,
        None,
        liquidity_by_order,
        &Arc::default(),
    )?;

    let mut first_fill_ts_us = None;
    let mut last_fill_ts_us = None;
    for fill in fill_events {
        let key = (fill.event.symbol.as_str().to_owned(), fill.event.venue_code);
        let state = states
            .entry(key)
            .or_insert_with(|| VenueState::new(&fill.event));
        state
            .apply_fill(
                &fill.event,
                fill.event.amount_update,
                fill.side,
                &fee_rates,
                fill.liquidity,
                fill.fill_ts_us(),
            )
            .with_context(|| {
                format!(
                    "failed to apply source {} record {}",
                    source.id,
                    fill.event.record_key()
                )
            })?;
        first_fill_ts_us.get_or_insert(fill.fill_ts_us());
        last_fill_ts_us = Some(fill.fill_ts_us());
    }

    for key in mark_overrides.keys() {
        if !states.contains_key(key) {
            bail!(
                "mark override for source {} symbol {} venue {} has no position or fills",
                source.id,
                key.0,
                key.1
            );
        }
    }

    let mut symbol_builders = BTreeMap::<String, SymbolReportBuilder>::new();
    for ((symbol, venue_code), state) in states {
        let mark_override = mark_overrides.get(&(symbol.clone(), venue_code)).copied();
        symbol_builders
            .entry(symbol)
            .or_default()
            .push(state.report(mark_override));
    }

    let symbols = symbol_builders
        .into_iter()
        .map(|(symbol, builder)| builder.finish(symbol))
        .collect::<Vec<_>>();
    let mut totals = NavTotals::default();
    for symbol in &symbols {
        totals.add(symbol.totals);
    }

    Ok(SourceNavReport {
        source_id: source.id.clone(),
        account: source.display_name().to_string(),
        configured_venue: source.venue.clone(),
        estimated_fee_rate: Some(fee_rates.taker),
        maker_fee_rate: Some(fee_rates.maker),
        taker_fee_rate: Some(fee_rates.taker),
        quote_fee_rates: fee_rates.by_quote.clone(),
        initial_position_snapshot_ts_us: snapshot_ts_us,
        initial_position_count: snapshot.map_or(0, |value| value.positions.len()),
        order_event_count,
        ignored_at_or_before_snapshot_event_count,
        ignored_non_fill_event_count,
        first_fill_ts_us,
        last_fill_ts_us,
        totals: totals.cleaned(),
        symbols,
        execution_sources: Vec::new(),
    })
}

fn validated_fill_side(source: &SourceConfig, event: &NavEvent) -> Result<Option<Side>> {
    if !event.amount_update.is_finite() || event.amount_update < 0.0 {
        bail!(
            "source {} record {} has invalid amount_update {}",
            source.id,
            event.record_key(),
            event.amount_update
        );
    }
    if event.amount_update == 0.0 {
        return Ok(None);
    }
    validate_positive(event.price, "fill price").with_context(|| {
        format!(
            "source {} record {} cannot be applied",
            source.id,
            event.record_key()
        )
    })?;
    if event.symbol.trim().is_empty() {
        bail!(
            "source {} record {} has an empty symbol",
            source.id,
            event.record_key()
        );
    }
    match event.side_code {
        1 => Ok(Some(Side::Buy)),
        2 => Ok(Some(Side::Sell)),
        value => bail!(
            "source {} record {} has unsupported side code {}",
            source.id,
            event.record_key(),
            value
        ),
    }
}

pub fn rebuild_nav_from_rocksdb(
    config: &AppConfig,
    selected_source_ids: &[String],
) -> Result<NavReport> {
    rebuild_nav_from_rocksdb_with_marks(config, selected_source_ids, &SourceMarkOverrides::new())
}

pub fn rebuild_nav_from_rocksdb_with_marks(
    config: &AppConfig,
    selected_source_ids: &[String],
    mark_overrides: &SourceMarkOverrides,
) -> Result<NavReport> {
    rebuild_nav_from_rocksdb_with_inputs(
        config,
        selected_source_ids,
        mark_overrides,
        &SourcePositionSnapshots::new(),
    )
}

pub fn rebuild_nav_from_rocksdb_with_snapshots(
    config: &AppConfig,
    selected_source_ids: &[String],
    snapshots: &SourcePositionSnapshots,
) -> Result<NavReport> {
    rebuild_nav_from_rocksdb_with_strategy_snapshots(
        config,
        selected_source_ids,
        snapshots,
        &SourceStrategyPositionSnapshots::new(),
    )
}

pub fn rebuild_nav_from_rocksdb_with_strategy_snapshots(
    config: &AppConfig,
    selected_source_ids: &[String],
    snapshots: &SourcePositionSnapshots,
    strategy_snapshots: &SourceStrategyPositionSnapshots,
) -> Result<NavReport> {
    let histories = load_nav_source_histories(config, selected_source_ids)?;
    rebuild_nav_from_histories_with_strategy_snapshots(
        config,
        selected_source_ids,
        snapshots,
        strategy_snapshots,
        &histories,
    )
}

pub fn rebuild_nav_timeline_from_rocksdb_with_snapshots(
    config: &AppConfig,
    request: NavTimelineRequest,
    snapshots: &SourcePositionSnapshots,
) -> Result<NavTimelineReport> {
    rebuild_nav_timeline_from_rocksdb_with_strategy_snapshots(
        config,
        request,
        snapshots,
        &SourceStrategyPositionSnapshots::new(),
    )
}

pub fn rebuild_nav_timeline_from_rocksdb_with_strategy_snapshots(
    config: &AppConfig,
    request: NavTimelineRequest,
    snapshots: &SourcePositionSnapshots,
    strategy_snapshots: &SourceStrategyPositionSnapshots,
) -> Result<NavTimelineReport> {
    let histories = load_nav_source_histories(config, &request.selected_source_ids)?;
    rebuild_nav_timeline_from_histories_with_strategy_snapshots(
        config,
        request,
        snapshots,
        strategy_snapshots,
        &histories,
    )
}

pub fn rebuild_nav_timeline_from_histories_with_snapshots(
    config: &AppConfig,
    request: NavTimelineRequest,
    snapshots: &SourcePositionSnapshots,
    histories: &NavSourceHistories,
) -> Result<NavTimelineReport> {
    rebuild_nav_timeline_from_histories_with_strategy_snapshots(
        config,
        request,
        snapshots,
        &SourceStrategyPositionSnapshots::new(),
        histories,
    )
}

pub fn rebuild_nav_timeline_from_histories_with_strategy_snapshots(
    config: &AppConfig,
    request: NavTimelineRequest,
    snapshots: &SourcePositionSnapshots,
    strategy_snapshots: &SourceStrategyPositionSnapshots,
    histories: &NavSourceHistories,
) -> Result<NavTimelineReport> {
    rebuild_nav_timeline_with_cache(
        config,
        request,
        snapshots,
        strategy_snapshots,
        histories,
        None,
        None,
        None,
    )
}

fn rebuild_nav_timeline_with_cache(
    config: &AppConfig,
    request: NavTimelineRequest,
    snapshots: &SourcePositionSnapshots,
    strategy_snapshots: &SourceStrategyPositionSnapshots,
    histories: &NavSourceHistories,
    cached: Option<(&NavTimelineCache, bool)>,
    prices: Option<&MinuteMarks>,
    alignment: Option<minute_marks::Alignment<'_>>,
) -> Result<NavTimelineReport> {
    if request.end_ts_us < 0 {
        bail!("end timestamp must not be negative");
    }
    let selected = select_sources(config, &request.selected_source_ids)?;
    let selected_ids = selected
        .iter()
        .map(|source| source.id.as_str())
        .collect::<BTreeSet<_>>();
    for source_id in snapshots.keys() {
        if !selected_ids.contains(source_id.as_str()) {
            bail!("position snapshots contain unselected source {source_id}");
        }
    }
    for source_id in strategy_snapshots.keys() {
        if !selected_ids.contains(source_id.as_str()) {
            bail!("strategy position snapshots contain unselected source {source_id}");
        }
    }

    let mut runtimes = Vec::<TimelineSourceState>::with_capacity(selected.len());
    let mut source_events = Vec::with_capacity(selected.len());
    let mut available_symbols = BTreeSet::<String>::new();
    let mut available_strategies = BTreeSet::<String>::new();
    let mut source_anchors = Vec::<i64>::new();
    let selected_source_ids = selected
        .iter()
        .map(|source| source.id.clone())
        .collect::<Vec<_>>();

    for source in selected {
        let fee_rates = source.nav_fee_rates()?;
        let cached_source = cached
            .and_then(|(cache, allocation)| cache.sources.get(&(source.id.clone(), allocation)));
        let uncached_prepared;
        let prepared = if let Some(cached) = cached_source {
            &cached.prepared
        } else {
            let history = histories
                .get(&source.id)
                .with_context(|| format!("NAV history is missing selected source {}", source.id))?;
            uncached_prepared = prepare_source_events(
                source,
                history.events.clone(),
                snapshots.get(&source.id),
                strategy_snapshots.get(&source.id),
                &history.liquidity_by_order,
                &history.allocations,
            )
            .with_context(|| format!("failed to prepare source {} timeline", source.id))?;
            &uncached_prepared
        };
        // Trimming the RAM tail must not move the factual history start for an
        // account without an initial-position snapshot. The cached report keeps
        // that lifetime anchor even when its first fill is no longer in RAM.
        let first_fill_ts_us = cached_source
            .and_then(|cached| cached.report.first_fill_ts_us)
            .or_else(|| prepared.fill_events.front().map(|fill| fill.fill_ts_us()))
            .filter(|ts| *ts <= request.end_ts_us);
        let snapshot_ts_us = prepared
            .snapshot_ts_us
            .filter(|snapshot_ts| *snapshot_ts <= request.end_ts_us);
        if let Some(anchor) = snapshot_ts_us.or(first_fill_ts_us) {
            source_anchors.push(anchor);
        }

        let initial_symbols = prepared
            .initial_states
            .keys()
            .map(|(symbol, _)| symbol.clone())
            .chain(
                prepared
                    .initial_strategy_states
                    .keys()
                    .map(|(_, symbol, _)| symbol.clone()),
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        if snapshot_ts_us.is_some() {
            available_symbols.extend(initial_symbols.iter().cloned());
            available_strategies.extend(
                prepared
                    .initial_strategy_states
                    .keys()
                    .map(|(strategy, _, _)| strategy.clone()),
            );
        }
        for a in prepared
            .allocations
            .iter()
            .filter(|a| a.snapshot_ts_us <= request.end_ts_us)
        {
            for p in &a.positions {
                available_symbols.insert(p.symbol.clone());
                available_strategies.insert(p.strategy.clone());
            }
        }
        let strategy_allocation_active = prepared.strategy_allocation_active;
        if strategy_allocation_active {
            available_strategies.insert(UNALLOCATED_STRATEGY.to_string());
        }
        let checkpoint = cached_source.and_then(|cached| {
            request.start_ts_us.and_then(|start| {
                cached.checkpoints.get(
                    cached
                        .checkpoints
                        .partition_point(|cp| cp.ts_us <= start)
                        .checked_sub(1)?,
                )
            })
        });
        if let Some(cached) = cached_source {
            available_symbols.extend(
                cached
                    .symbols
                    .iter()
                    .filter(|(_, ts)| **ts <= request.end_ts_us)
                    .map(|(symbol, _)| symbol.clone()),
            );
            available_strategies.extend(
                cached
                    .strategies
                    .iter()
                    .filter(|(_, ts)| **ts <= request.end_ts_us)
                    .map(|(strategy, _)| strategy.clone()),
            );
        }
        let first_fill = checkpoint.map_or(0, |cp| cp.next_fill);
        let last_fill = fill_partition_point(&prepared.fill_events, |fill| {
            fill.fill_ts_us() <= request.end_ts_us
        });
        let fills = prepared
            .fill_events
            .take(last_fill)
            .skip(first_fill.min(last_fill));
        if cached_source.is_none() {
            for fill in &fills {
                available_symbols.insert(fill.event.symbol.as_str().to_owned());
                for (strategy, _) in fill.allocations()? {
                    available_strategies.insert(
                        (strategy_allocation_active && is_system_position_close(&strategy))
                            .then(|| UNALLOCATED_STRATEGY.to_owned())
                            .unwrap_or(strategy),
                    );
                }
            }
        }
        let aligned = |ts: i64| ts.rem_euclid(crate::agg_trade::BUCKET_US) == 0;
        let aggregate = cached
            .and_then(|(cache, _)| cache.aggregate_store.as_ref())
            .filter(|_| {
                config.dashboard.agg_trade_sources.contains(&source.id)
                    && aligned(request.tick_interval_us.unwrap_or(NAV_TICK_INTERVAL_US))
            })
            .map(|store| &store.0);
        source_events.push(TimelineSourceEvents {
            aggregate,
            window: 0..request.end_ts_us,
            ends: alignment.map_or(&[], |a| a.ends),
            cold: cached_source.map_or(&[], |s| s.prepared.cold_events.as_slice()),
            id: &source.id,
            snapshot: snapshot_ts_us,
            fills,
        });
        let _ = fee_rates;
        runtimes.push(match checkpoint {
            Some(cp) => cp.state.clone(),
            None => initial_timeline_state(source, prepared)?,
        });
    }

    let earliest_start_ts_us = source_anchors.into_iter().min();
    let start_ts_us = request.resolved_start_ts_us(earliest_start_ts_us);
    let earliest_start_ts_us = earliest_start_ts_us.unwrap_or(start_ts_us);
    if request.end_ts_us < start_ts_us {
        bail!("end timestamp must be greater than or equal to start timestamp");
    }

    let available_symbols = available_symbols.into_iter().collect::<Vec<_>>();
    let mut available_strategies = available_strategies.into_iter().collect::<Vec<_>>();
    let selected_symbols =
        select_timeline_symbols(&available_symbols, request.selected_symbols.into_iter())?;
    let selected_symbol_set = selected_symbols.iter().cloned().collect::<BTreeSet<_>>();

    for source in &mut source_events {
        source.window.start = start_ts_us;
    }
    let streams = source_events
        .iter()
        .enumerate()
        .map(|(index, source)| source.events(index));
    // Merge only stream heads. The common single-account path just walks its slice.
    let mut timeline_events = if source_events.len() == 1 {
        itertools::Either::Left(source_events[0].events(0))
    } else {
        itertools::Either::Right(streams.kmerge_by(|left, right| {
            left.ts_us()
                .cmp(&right.ts_us())
                .then_with(|| left.rank().cmp(&right.rank()))
                .then_with(|| left.source_id().cmp(right.source_id()))
                .then_with(|| left.record_tie_breaker().cmp(&right.record_tie_breaker()))
                .is_lt()
        }))
    }
    .peekable();

    for runtime in &mut runtimes {
        runtime.activate_snapshot_at(start_ts_us);
    }
    while let Some(event) = timeline_events.next_if(|event| event.ts_us() < start_ts_us) {
        apply_timeline_event(&mut runtimes, &event)?;
    }

    for runtime in &mut runtimes {
        runtime.advance_allocations(start_ts_us, false)?;
    }
    minute_marks::apply(prices, &mut runtimes, &selected_symbol_set, start_ts_us)?;
    let collecting_marks = prices.is_some_and(MinuteMarks::collecting);
    let (baselines, strategy_baselines) = if collecting_marks {
        Default::default()
    } else {
        (
            timeline_totals_by_symbol(&runtimes),
            timeline_totals_by_strategy_symbol(&runtimes),
        )
    };
    let mut aligned_cta_summaries = BTreeMap::new();
    let mut aligned_strategy_summaries = BTreeMap::new();
    let compare_strategies = matches!(selected_source_ids.as_slice(), [source]
        if config.dashboard.strategy_twap_sources.contains(source));
    let mut aligned_ticks = alignment
        .into_iter()
        .flat_map(|a| a.ends.iter().copied())
        .filter(|ts| (start_ts_us..request.end_ts_us).contains(ts))
        .peekable();
    let mut capture_before = |boundary: i64, runtimes: &[TimelineSourceState]| {
        let Some(alignment) = alignment else { return };
        while aligned_ticks.peek().is_some_and(|ts| *ts < boundary) {
            let ts = aligned_ticks.next().unwrap();
            // Advance a copy to the exact comparison endpoint. Factual chart
            // ticks retain their own marks and allocation order.
            let mut endpoint = runtimes.to_vec();
            let advanced = endpoint.iter_mut().try_for_each(|runtime| {
                runtime.activate_snapshot_at(ts);
                runtime.advance_allocations(ts, true)
            });
            if advanced.is_err()
                || minute_marks::apply(
                    Some(alignment.marks),
                    &mut endpoint,
                    &selected_symbol_set,
                    ts,
                )
                .is_err()
            {
                continue;
            }
            if !collecting_marks {
                let current = timeline_totals_by_strategy_symbol(&endpoint);
                if compare_strategies {
                    let strategies =
                        strategy_window_totals(&current, &strategy_baselines, &selected_symbol_set);
                    // The report can extend beyond this comparison. Only the
                    // FIFO at the exact cutoff can establish carried exposure.
                    let held = endpoint
                        .iter()
                        .flat_map(|runtime| &runtime.strategy_states)
                        .filter(|((_, symbol, _), state)| {
                            selected_symbol_set.contains(symbol)
                                && (!state.fifo.longs.is_empty() || !state.fifo.shorts.is_empty())
                        })
                        .map(|((name, _, _), _)| name.as_str())
                        .collect::<BTreeSet<_>>();
                    aligned_strategy_summaries.insert(
                        ts,
                        strategies
                            .into_iter()
                            .filter(|(name, _)| is_cta_strategy(name))
                            .map(|(name, totals)| {
                                (
                                    name.to_owned(),
                                    AlignedStrategySummary {
                                        totals: totals.cleaned(),
                                        has_position: held.contains(name),
                                    },
                                )
                            })
                            .collect(),
                    );
                }
                aligned_cta_summaries.insert(
                    ts,
                    cta_window_totals(&current, &strategy_baselines, &selected_symbol_set),
                );
            }
        }
    };
    let tick_interval_us = request.tick_interval_us.unwrap_or(NAV_TICK_INTERVAL_US);
    anyhow::ensure!(tick_interval_us > 0, "invalid timeline tick interval");
    let series_limit = request.max_points.clamp(100, 800);
    let mut points = sampling::Samples::new(
        start_ts_us,
        request.end_ts_us,
        tick_interval_us,
        request.max_points.max(2),
    );
    let mut points_by_symbol = selected_symbols
        .iter()
        .cloned()
        .map(|symbol| {
            (
                symbol,
                sampling::Samples::new(
                    start_ts_us,
                    request.end_ts_us,
                    tick_interval_us,
                    series_limit,
                ),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut points_by_strategy = available_strategies
        .iter()
        .cloned()
        .map(|strategy| {
            (
                strategy,
                sampling::Samples::new(
                    start_ts_us,
                    request.end_ts_us,
                    tick_interval_us,
                    series_limit,
                ),
            )
        })
        .collect::<BTreeMap<_, _>>();

    push_timeline_sample(
        start_ts_us,
        false,
        &mut runtimes,
        &baselines,
        &strategy_baselines,
        &selected_symbols,
        &selected_symbol_set,
        &available_strategies,
        &mut points,
        &mut points_by_symbol,
        &mut points_by_strategy,
        prices,
    )?;

    // Capture fixed-interval points while
    // applying events instead of building one complete strategy/symbol series per fill.
    let tick_interval_us = request.tick_interval_us.unwrap_or(NAV_TICK_INTERVAL_US);
    anyhow::ensure!(tick_interval_us > 0, "invalid timeline tick interval");
    let mut next_tick_ts_us = next_timeline_tick(start_ts_us, tick_interval_us);
    while let Some(event_ts_us) = timeline_events.peek().map(TimelineEvent::ts_us) {
        if event_ts_us > request.end_ts_us {
            break;
        }
        while next_tick_ts_us < event_ts_us && next_tick_ts_us < request.end_ts_us {
            capture_before(next_tick_ts_us, &runtimes);
            push_timeline_sample(
                next_tick_ts_us,
                true,
                &mut runtimes,
                &baselines,
                &strategy_baselines,
                &selected_symbols,
                &selected_symbol_set,
                &available_strategies,
                &mut points,
                &mut points_by_symbol,
                &mut points_by_strategy,
                prices,
            )?;
            let advanced_tick_ts_us = next_tick_ts_us.saturating_add(tick_interval_us);
            if advanced_tick_ts_us == next_tick_ts_us {
                break;
            }
            next_tick_ts_us = advanced_tick_ts_us;
        }

        capture_before(event_ts_us, &runtimes);
        while let Some(event) = timeline_events.next_if(|event| event.ts_us() == event_ts_us) {
            apply_timeline_event(&mut runtimes, &event)?;
        }
        if next_tick_ts_us == event_ts_us && next_tick_ts_us <= request.end_ts_us {
            push_timeline_sample(
                next_tick_ts_us,
                true,
                &mut runtimes,
                &baselines,
                &strategy_baselines,
                &selected_symbols,
                &selected_symbol_set,
                &available_strategies,
                &mut points,
                &mut points_by_symbol,
                &mut points_by_strategy,
                prices,
            )?;
            let advanced_tick_ts_us = next_tick_ts_us.saturating_add(tick_interval_us);
            if advanced_tick_ts_us != next_tick_ts_us {
                next_tick_ts_us = advanced_tick_ts_us;
            }
        }
    }
    while next_tick_ts_us < request.end_ts_us {
        capture_before(next_tick_ts_us, &runtimes);
        push_timeline_sample(
            next_tick_ts_us,
            true,
            &mut runtimes,
            &baselines,
            &strategy_baselines,
            &selected_symbols,
            &selected_symbol_set,
            &available_strategies,
            &mut points,
            &mut points_by_symbol,
            &mut points_by_strategy,
            prices,
        )?;
        let advanced_tick_ts_us = next_tick_ts_us.saturating_add(tick_interval_us);
        if advanced_tick_ts_us == next_tick_ts_us {
            break;
        }
        next_tick_ts_us = advanced_tick_ts_us;
    }
    capture_before(request.end_ts_us, &runtimes);
    for runtime in &mut runtimes {
        runtime.activate_snapshot_at(request.end_ts_us);
        runtime.advance_allocations(request.end_ts_us, true)?;
    }
    push_timeline_sample(
        request.end_ts_us,
        true,
        &mut runtimes,
        &baselines,
        &strategy_baselines,
        &selected_symbols,
        &selected_symbol_set,
        &available_strategies,
        &mut points,
        &mut points_by_symbol,
        &mut points_by_strategy,
        prices,
    )?;
    if collecting_marks {
        return Ok(NavTimelineReport::default());
    }

    let current_totals = timeline_totals_by_symbol(&runtimes);
    let cta_summary = cta_window_totals(
        &timeline_totals_by_strategy_symbol(&runtimes),
        &strategy_baselines,
        &selected_symbol_set,
    );
    let mut symbols = timeline_symbol_reports(&runtimes);
    if prices.is_some() {
        symbols.retain(|symbol| selected_symbol_set.contains(&symbol.symbol));
    }
    for symbol in &mut symbols {
        let current = current_totals
            .get(&symbol.symbol)
            .copied()
            .unwrap_or_default();
        let baseline = baselines.get(&symbol.symbol).copied().unwrap_or_default();
        symbol.totals = current.difference(baseline);
    }
    let mut summary = NavTotals::default();
    for symbol in symbols
        .iter()
        .filter(|symbol| selected_symbol_set.contains(&symbol.symbol))
    {
        summary.add(symbol.totals);
    }
    summary = summary.cleaned();

    let fixed_point_count = points.len();
    let points = points.finish();
    let mut sampled = points.len() < fixed_point_count;

    let symbol_points = selected_symbols
        .iter()
        .map(|symbol| {
            let raw = points_by_symbol.remove(symbol).unwrap_or_default();
            let fixed_point_count = raw.len();
            let points = raw.finish();
            sampled |= points.len() < fixed_point_count;
            SymbolNavTimeline {
                symbol: symbol.clone(),
                points,
            }
        })
        .collect();
    let mut strategy_points = available_strategies
        .iter()
        .map(|strategy| {
            let raw = points_by_strategy.remove(strategy).unwrap_or_default();
            let fixed_point_count = raw.len();
            let points = raw.finish();
            sampled |= points.len() < fixed_point_count;
            let (symbol_count, gross_position_value_quote, net_position_value_quote) =
                timeline_strategy_position_values(strategy, &runtimes, &selected_symbol_set);
            StrategyNavTimeline {
                strategy: strategy.clone(),
                symbol_count,
                gross_position_value_quote,
                net_position_value_quote,
                summary: points.last().map(|point| point.totals).unwrap_or_default(),
                points,
            }
        })
        .collect::<Vec<_>>();

    let empty_virtual_strategies = strategy_points
        .iter()
        .filter(|timeline| {
            (matches!(
                timeline.strategy.as_str(),
                UNALLOCATED_STRATEGY | INITIAL_POSITION_STRATEGY
            ) || is_system_position_close(&timeline.strategy))
                && timeline.gross_position_value_quote == 0.0
                && timeline.summary == NavTotals::default()
                && timeline.points.iter().all(|point| {
                    point.gross_position_value_quote == 0.0 && point.totals == NavTotals::default()
                })
        })
        .map(|timeline| timeline.strategy.clone())
        .collect::<BTreeSet<_>>();
    available_strategies.retain(|strategy| !empty_virtual_strategies.contains(strategy));
    strategy_points.retain(|timeline| !empty_virtual_strategies.contains(&timeline.strategy));

    Ok(NavTimelineReport {
        valuation: if prices.is_some() {
            minute_marks::VALUATION
        } else {
            "quantity_fifo_window_delta"
        },
        earliest_start_ts_us,
        start_ts_us,
        end_ts_us: request.end_ts_us,
        selected_source_ids,
        available_symbols,
        selected_symbols,
        available_strategies,
        summary,
        symbols,
        points,
        symbol_points,
        strategy_points,
        sampled,
        cta_summary,
        aligned_cta_summaries,
        aligned_strategy_summaries,
    })
}

/// Rebuilds one account strategy's PnL at raw fill timestamps.
///
/// The initial row is always zero at `start_ts_us`. Fills before the window are
/// applied solely to establish the FIFO baseline. The terminal row always
/// reflects the exact end-of-window PnL, including a mark set by another
/// strategy's fill in the same account.
pub fn rebuild_strategy_pnl_from_histories_with_snapshots(
    config: &AppConfig,
    request: StrategyPnlRequest,
    snapshots: &SourcePositionSnapshots,
    histories: &NavSourceHistories,
) -> Result<StrategyPnlReport> {
    rebuild_strategy_pnl_from_histories_with_strategy_snapshots(
        config,
        request,
        snapshots,
        &SourceStrategyPositionSnapshots::new(),
        histories,
    )
}

pub fn rebuild_strategy_pnl_from_histories_with_strategy_snapshots(
    config: &AppConfig,
    request: StrategyPnlRequest,
    snapshots: &SourcePositionSnapshots,
    strategy_snapshots: &SourceStrategyPositionSnapshots,
    histories: &NavSourceHistories,
) -> Result<StrategyPnlReport> {
    rebuild_strategy_pnl_with_prices(
        config,
        request,
        snapshots,
        strategy_snapshots,
        histories,
        None,
    )
}

fn rebuild_strategy_pnl_with_prices(
    config: &AppConfig,
    request: StrategyPnlRequest,
    snapshots: &SourcePositionSnapshots,
    strategy_snapshots: &SourceStrategyPositionSnapshots,
    histories: &NavSourceHistories,
    prices: Option<&MinuteMarks>,
) -> Result<StrategyPnlReport> {
    replay_strategy_pnl(config, request, prices, |source| {
        let history = histories
            .get(&source.id)
            .with_context(|| format!("NAV history is missing selected source {}", source.id))?;
        prepare_source_events(
            source,
            history.events.clone(),
            snapshots.get(&source.id),
            strategy_snapshots.get(&source.id),
            &history.liquidity_by_order,
            &history.allocations,
        )
        .map(std::borrow::Cow::Owned)
        .with_context(|| format!("failed to prepare source {} strategy PnL", source.id))
    })
}

fn replay_strategy_pnl<'a>(
    config: &AppConfig,
    request: StrategyPnlRequest,
    prices: Option<&MinuteMarks>,
    prepared_for: impl Fn(&SourceConfig) -> Result<std::borrow::Cow<'a, PreparedSourceEvents>>,
) -> Result<StrategyPnlReport> {
    if request.start_ts_us < 0 {
        bail!("start timestamp must not be negative");
    }
    if request.end_ts_us < request.start_ts_us {
        bail!("end timestamp must be greater than or equal to start timestamp");
    }
    if strategy_from_from_key(&format!(
        "{BATCH_EXEC_FROM_KEY_PREFIX}{}",
        request.strategy_name
    )) != request.strategy_name
    {
        bail!("strategy_name has an invalid format");
    }

    let ids = crate::managed_accounts::expand(config, std::slice::from_ref(&request.source_id))
        .map_err(anyhow::Error::msg)?;
    let selected = select_sources(config, &ids)?;
    let mut runtimes = Vec::new();
    let mut fills = Vec::new();
    let mut symbols = BTreeSet::new();
    for source in &selected {
        let prepared = prepared_for(source)?;
        symbols.extend(prepared.initial_states.keys().map(|(s, _)| s.clone()));
        symbols.extend(
            prepared
                .initial_strategy_states
                .keys()
                .map(|(_, s, _)| s.clone()),
        );
        symbols.extend(
            prepared
                .fill_events
                .iter()
                .map(|f| f.event.symbol.as_str().to_owned()),
        );
        let mut runtime = initial_timeline_state(source, &prepared)?;
        runtime.activate_snapshot_at(request.start_ts_us);
        let window_start = fill_partition_point(&prepared.fill_events, |fill| {
            fill.fill_ts_us() < request.start_ts_us
        });
        let window_end = fill_partition_point(&prepared.fill_events, |fill| {
            fill.fill_ts_us() <= request.end_ts_us
        });
        for fill in prepared.fill_events.iter().take(window_start) {
            runtime.apply_fill(fill)?;
        }
        for fill in prepared
            .fill_events
            .iter()
            .skip(window_start)
            .take(window_end - window_start)
        {
            fills.push((runtimes.len(), fill.clone()));
        }
        runtimes.push(runtime);
    }
    minute_marks::apply(prices, &mut runtimes, &symbols, request.start_ts_us)?;
    for runtime in &mut runtimes {
        runtime.advance_allocations(request.start_ts_us, false)?;
    }
    let total = |runtimes: &[TimelineSourceState]| {
        let mut total = NavTotals::default();
        for runtime in runtimes {
            total.add(strategy_totals(runtime, &request.strategy_name));
        }
        total
    };
    let baseline = total(&runtimes);
    let mut rows = vec![StrategyPnlRow {
        execution_source_id: None,
        row_kind: StrategyPnlRowKind::WindowStart,
        ts_us: request.start_ts_us,
        record_key: None,
        symbol: None,
        venue: None,
        totals: NavTotals::default(),
    }];
    fills.sort_by(|(a, x), (b, y)| {
        x.fill_ts_us()
            .cmp(&y.fill_ts_us())
            .then_with(|| selected[*a].id.cmp(&selected[*b].id))
            .then_with(|| x.event.cmp_record_key(&y.event))
    });
    for (index, fill) in fills {
        let is_strategy_fill = fill.allocations()?.any(|(fill_strategy, _)| {
            fill_strategy == request.strategy_name
                || (runtimes[index].strategy_allocation_active
                    && request.strategy_name == UNALLOCATED_STRATEGY
                    && is_system_position_close(&fill_strategy))
        });
        runtimes[index].apply_fill(&fill)?;
        if is_strategy_fill {
            minute_marks::apply(prices, &mut runtimes, &symbols, fill.fill_ts_us())?;
            rows.push(StrategyPnlRow {
                execution_source_id: Some(selected[index].id.clone()),
                row_kind: StrategyPnlRowKind::Fill,
                ts_us: fill.fill_ts_us(),
                record_key: Some(fill.event.record_key().into()),
                symbol: Some(fill.event.symbol.as_str().to_owned()),
                venue: Some(fill.event.venue().into_owned()),
                totals: total(&runtimes).difference(baseline),
            });
        }
    }
    for runtime in &mut runtimes {
        runtime.activate_snapshot_at(request.end_ts_us);
        runtime.advance_allocations(request.end_ts_us, true)?;
    }
    minute_marks::apply(prices, &mut runtimes, &symbols, request.end_ts_us)?;
    rows.push(StrategyPnlRow {
        execution_source_id: None,
        row_kind: StrategyPnlRowKind::WindowEnd,
        ts_us: request.end_ts_us,
        record_key: None,
        symbol: None,
        venue: None,
        totals: total(&runtimes).difference(baseline),
    });

    Ok(StrategyPnlReport {
        valuation: if prices.is_some() {
            minute_marks::VALUATION
        } else {
            "quantity_fifo_window_delta"
        },
        source_id: request.source_id.clone(),
        account: config
            .accounts
            .get(&request.source_id)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| selected[0].display_name().to_string()),
        strategy_name: request.strategy_name,
        start_ts_us: request.start_ts_us,
        end_ts_us: request.end_ts_us,
        rows,
    })
}

fn rebuild_nav_from_rocksdb_with_inputs(
    config: &AppConfig,
    selected_source_ids: &[String],
    mark_overrides: &SourceMarkOverrides,
    snapshots: &SourcePositionSnapshots,
) -> Result<NavReport> {
    let histories = load_nav_source_histories(config, selected_source_ids)?;
    rebuild_nav_from_histories_with_inputs(
        config,
        selected_source_ids,
        mark_overrides,
        snapshots,
        &histories,
    )
}

pub fn rebuild_nav_from_histories_with_snapshots(
    config: &AppConfig,
    selected_source_ids: &[String],
    snapshots: &SourcePositionSnapshots,
    histories: &NavSourceHistories,
) -> Result<NavReport> {
    rebuild_nav_from_histories_with_strategy_snapshots(
        config,
        selected_source_ids,
        snapshots,
        &SourceStrategyPositionSnapshots::new(),
        histories,
    )
}

pub fn rebuild_nav_from_histories_with_strategy_snapshots(
    config: &AppConfig,
    selected_source_ids: &[String],
    snapshots: &SourcePositionSnapshots,
    strategy_snapshots: &SourceStrategyPositionSnapshots,
    histories: &NavSourceHistories,
) -> Result<NavReport> {
    let selected = select_sources(config, selected_source_ids)?;
    let selected_ids = selected
        .iter()
        .map(|source| source.id.as_str())
        .collect::<BTreeSet<_>>();
    for source_id in snapshots.keys() {
        if !selected_ids.contains(source_id.as_str()) {
            bail!("position snapshots contain unselected source {source_id}");
        }
    }
    for source_id in strategy_snapshots.keys() {
        if !selected_ids.contains(source_id.as_str()) {
            bail!("strategy position snapshots contain unselected source {source_id}");
        }
    }

    let mut sources = Vec::with_capacity(selected.len());
    for source in selected {
        let history = histories
            .get(&source.id)
            .with_context(|| format!("NAV history is missing selected source {}", source.id))?;
        let effective_snapshot = effective_position_snapshot(
            snapshots.get(&source.id),
            strategy_snapshots.get(&source.id),
        )?;
        sources.push(estimate_source_events_with_snapshot_and_liquidity(
            source,
            history.events.clone(),
            &VenueMarkOverrides::new(),
            effective_snapshot.as_ref(),
            &history.liquidity_by_order,
        )?);
    }
    Ok(aggregate_source_reports(sources))
}

fn effective_position_snapshot(
    snapshot: Option<&PositionSnapshot>,
    strategy_snapshot: Option<&StrategyPositionSnapshot>,
) -> Result<Option<PositionSnapshot>> {
    let use_strategy_snapshot = strategy_snapshot.is_some_and(|strategy_snapshot| {
        snapshot.is_none_or(|snapshot| strategy_snapshot.snapshot_ts_us >= snapshot.snapshot_ts_us)
    });
    if use_strategy_snapshot {
        strategy_snapshot
            .expect("strategy snapshot was checked")
            .account_snapshot()
            .map(Some)
    } else {
        Ok(snapshot.cloned())
    }
}

fn rebuild_nav_from_histories_with_inputs(
    config: &AppConfig,
    selected_source_ids: &[String],
    mark_overrides: &SourceMarkOverrides,
    snapshots: &SourcePositionSnapshots,
    histories: &NavSourceHistories,
) -> Result<NavReport> {
    let selected = select_sources(config, selected_source_ids)?;
    let selected_ids = selected
        .iter()
        .map(|source| source.id.as_str())
        .collect::<BTreeSet<_>>();
    for source_id in mark_overrides.keys() {
        if !selected_ids.contains(source_id.as_str()) {
            bail!("mark overrides contain unselected source {source_id}");
        }
    }
    for source_id in snapshots.keys() {
        if !selected_ids.contains(source_id.as_str()) {
            bail!("position snapshots contain unselected source {source_id}");
        }
    }

    let empty_marks = VenueMarkOverrides::new();
    let mut sources = Vec::with_capacity(selected.len());
    for source in selected {
        let history = histories
            .get(&source.id)
            .with_context(|| format!("NAV history is missing selected source {}", source.id))?;
        let source_marks = mark_overrides.get(&source.id).unwrap_or(&empty_marks);
        sources.push(estimate_source_events_with_snapshot_and_liquidity(
            source,
            history.events.clone(),
            source_marks,
            snapshots.get(&source.id),
            &history.liquidity_by_order,
        )?);
    }
    Ok(aggregate_source_reports(sources))
}

fn apply_timeline_event(
    runtimes: &mut [TimelineSourceState],
    event: &TimelineEvent<'_>,
) -> Result<()> {
    let runtime = &mut runtimes[event.source_index()];
    match event {
        TimelineEvent::Snapshot { ts_us, .. } => {
            runtime.activate_snapshot_at(*ts_us);
            Ok(())
        }
        TimelineEvent::Bucket { batch, db, .. } => runtime.apply_bucket(batch, db),
        TimelineEvent::Closing { ts_us, bucket, .. } => {
            runtime.advance_allocations(*ts_us, false)?;
            runtime.activate_snapshot_at(*ts_us);
            runtime.apply_closing((*bucket).clone());
            Ok(())
        }
        TimelineEvent::Fill { fill, .. } => runtime.apply_fill(fill),
    }
}

fn select_timeline_symbols(
    available_symbols: &[String],
    requested_symbols: impl IntoIterator<Item = String>,
) -> Result<Vec<String>> {
    let available = available_symbols.iter().cloned().collect::<BTreeSet<_>>();
    let mut requested = requested_symbols
        .into_iter()
        .map(|symbol| symbol.trim().to_ascii_uppercase())
        .filter(|symbol| !symbol.is_empty())
        .collect::<Vec<_>>();
    requested.sort();
    requested.dedup();
    if requested.is_empty() {
        return Ok(available_symbols.to_vec());
    }
    let selected = requested
        .into_iter()
        .filter(|symbol| available.contains(symbol))
        .collect::<Vec<_>>();
    if selected.is_empty() && !available_symbols.is_empty() {
        bail!("none of the requested symbols exist in the selected time range");
    }
    Ok(selected)
}

fn timeline_totals_by_symbol(runtimes: &[TimelineSourceState]) -> BTreeMap<String, NavTotals> {
    let mut totals = BTreeMap::<String, NavTotals>::new();
    for runtime in runtimes {
        for ((symbol, venue), state) in &runtime.states {
            totals.entry(symbol.clone()).or_default().add(
                state
                    .report(runtime.latest_marks.get(&(symbol.clone(), *venue)).copied())
                    .totals,
            );
        }
    }
    totals
}

fn timeline_totals_by_strategy_symbol(
    runtimes: &[TimelineSourceState],
) -> BTreeMap<(String, String), NavTotals> {
    let mut totals = BTreeMap::<(String, String), NavTotals>::new();
    for runtime in runtimes {
        for ((strategy, symbol, venue_code), state) in &runtime.strategy_states {
            let mark = runtime
                .latest_marks
                .get(&(symbol.clone(), *venue_code))
                .copied();
            totals
                .entry((strategy.clone(), symbol.clone()))
                .or_default()
                .add(state.report(mark).totals);
        }
        for (symbol, residual) in unallocated_symbol_totals(runtime) {
            totals
                .entry((UNALLOCATED_STRATEGY.to_string(), symbol))
                .or_default()
                .add(residual);
        }
    }
    totals
}

/// NAV totals owned by `__unallocated__`: the part of the account ledger that
/// named strategy ledgers do not explain. Under strategy allocation this
/// matches Exec's SYSTEM_POSITION_CLOSE ledger, which holds the account
/// position minus the sum of named strategy positions. System-close fills are
/// left unattributed so the residual absorbs them directly.
fn unallocated_symbol_totals(runtime: &TimelineSourceState) -> BTreeMap<String, NavTotals> {
    let mut totals = BTreeMap::<String, NavTotals>::new();
    if !runtime.strategy_allocation_active {
        return totals;
    }
    let mut attributed = BTreeMap::<(String, i16), NavTotals>::new();
    for ((_, symbol, venue_code), state) in &runtime.strategy_states {
        let mark = runtime
            .latest_marks
            .get(&(symbol.clone(), *venue_code))
            .copied();
        attributed
            .entry((symbol.clone(), *venue_code))
            .or_default()
            .add(state.report(mark).totals);
    }
    let mut keys = runtime
        .states
        .keys()
        .cloned()
        .collect::<BTreeSet<(String, i16)>>();
    keys.extend(attributed.keys().cloned());
    for (symbol, venue_code) in keys {
        let mark = runtime
            .latest_marks
            .get(&(symbol.clone(), venue_code))
            .copied();
        let account = runtime
            .states
            .get(&(symbol.clone(), venue_code))
            .map(|state| state.report(mark).totals)
            .unwrap_or_default();
        let residual = account.difference(
            attributed
                .get(&(symbol.clone(), venue_code))
                .copied()
                .unwrap_or_default(),
        );
        totals.entry(symbol).or_default().add(residual);
    }
    totals
}

fn ledger_positions_from_state(
    runtime: &TimelineSourceState,
    strategies_comparable: bool,
) -> crate::manager_ledger::ManagerSourceLedger {
    // Linear and spot FIFO lots are base quantities; the mark is irrelevant.
    let net = |state: &VenueState| state.fifo.long_quantity(1.0) - state.fifo.short_quantity(1.0);
    let mut accounts = BTreeMap::<String, crate::manager_ledger::LedgerQuantity>::new();
    for ((symbol, venue_code), state) in &runtime.states {
        if state.fifo.inverse {
            continue;
        }
        let entry = accounts
            .entry(crate::exec_routing::target_symbol(symbol, *venue_code))
            .or_default();
        entry.qty += net(state);
        let mark = runtime
            .latest_marks
            .get(&(symbol.clone(), *venue_code))
            .copied()
            .unwrap_or(state.latest_fill_price);
        if mark.is_finite() && mark > 0.0 {
            entry.mark = Some(mark);
        }
    }
    let strategies = strategies_comparable.then(|| {
        let mut strategies = BTreeMap::<String, BTreeMap<String, f64>>::new();
        for ((strategy, symbol, venue_code), state) in &runtime.strategy_states {
            if state.fifo.inverse || !is_cta_strategy(strategy) {
                continue;
            }
            *strategies
                .entry(strategy.clone())
                .or_default()
                .entry(crate::exec_routing::target_symbol(symbol, *venue_code))
                .or_default() += net(state);
        }
        strategies
    });
    crate::manager_ledger::ManagerSourceLedger {
        accounts,
        strategies,
    }
}

/// Residual base quantities owned by `__unallocated__` per symbol and venue:
/// account net quantity minus the sum of named strategy net quantities.
fn unallocated_venue_quantities(
    runtime: &TimelineSourceState,
    selected_symbols: &BTreeSet<String>,
) -> BTreeMap<(String, i16), f64> {
    let mut quantities = BTreeMap::<(String, i16), f64>::new();
    if !runtime.strategy_allocation_active {
        return quantities;
    }
    for ((symbol, venue_code), state) in &runtime.states {
        if selected_symbols.contains(symbol) {
            *quantities.entry((symbol.clone(), *venue_code)).or_default() +=
                state.report(None).net_quantity;
        }
    }
    for ((_, symbol, venue_code), state) in &runtime.strategy_states {
        if selected_symbols.contains(symbol) {
            *quantities.entry((symbol.clone(), *venue_code)).or_default() -=
                state.report(None).net_quantity;
        }
    }
    quantities
}

fn strategy_totals(runtime: &TimelineSourceState, strategy_name: &str) -> NavTotals {
    if strategy_name == UNALLOCATED_STRATEGY {
        let mut totals = NavTotals::default();
        for residual in unallocated_symbol_totals(runtime).values() {
            totals.add(*residual);
        }
        return totals.cleaned();
    }
    let mut totals = NavTotals::default();
    for ((strategy, symbol, venue_code), state) in &runtime.strategy_states {
        if strategy != strategy_name {
            continue;
        }
        let mark = runtime
            .latest_marks
            .get(&(symbol.clone(), *venue_code))
            .copied();
        totals.add(state.report(mark).totals);
    }
    totals.cleaned()
}

fn timeline_strategy_position_values(
    strategy: &str,
    runtimes: &[TimelineSourceState],
    selected_symbols: &BTreeSet<String>,
) -> (usize, f64, f64) {
    let mut symbols = BTreeSet::new();
    let mut gross_position_value_quote = 0.0;
    let mut net_position_value_quote = 0.0;
    for runtime in runtimes {
        if strategy == UNALLOCATED_STRATEGY {
            for ((symbol, venue_code), quantity) in
                unallocated_venue_quantities(runtime, selected_symbols)
            {
                if quantity.abs() <= 1e-12 {
                    continue;
                }
                let mark = runtime
                    .latest_marks
                    .get(&(symbol.clone(), venue_code))
                    .copied()
                    .or_else(|| {
                        runtime
                            .states
                            .get(&(symbol.clone(), venue_code))
                            .map(|state| state.latest_fill_price)
                    });
                let Some(mark) = mark else { continue };
                symbols.insert(symbol);
                gross_position_value_quote += quantity.abs() * mark;
                net_position_value_quote += quantity * mark;
            }
            continue;
        }
        for ((state_strategy, symbol, venue_code), state) in &runtime.strategy_states {
            if state_strategy != strategy || !selected_symbols.contains(symbol) {
                continue;
            }
            let mark = runtime
                .latest_marks
                .get(&(symbol.clone(), *venue_code))
                .copied();
            let report = state.report(mark);
            // Repeated fractional closes can leave a few floating-point ulps.
            // Below eight-decimal quote precision these virtual rows have no
            // reportable exposure. Preserve the FIFO, PnL, fees and raw fills.
            if (strategy == INITIAL_POSITION_STRATEGY || is_system_position_close(strategy))
                && report.long_position_value_quote.abs() + report.short_position_value_quote.abs()
                    < 1e-8
            {
                continue;
            }
            if report.long_quantity.abs() > 1e-12 || report.short_quantity.abs() > 1e-12 {
                symbols.insert(symbol.clone());
            }
            gross_position_value_quote +=
                report.long_position_value_quote.abs() + report.short_position_value_quote.abs();
            net_position_value_quote += report.net_position_value_quote;
        }
    }
    (
        symbols.len(),
        clean_zero(gross_position_value_quote),
        clean_zero(net_position_value_quote),
    )
}

fn timeline_symbol_reports(runtimes: &[TimelineSourceState]) -> Vec<AggregateSymbolNavReport> {
    let mut aggregate = BTreeMap::<String, AggregateSymbolBuilder>::new();
    for runtime in runtimes {
        let mut source_symbols = BTreeMap::<String, SymbolReportBuilder>::new();
        for ((symbol, venue), state) in &runtime.states {
            source_symbols
                .entry(symbol.clone())
                .or_default()
                .push(state.report(runtime.latest_marks.get(&(symbol.clone(), *venue)).copied()));
        }
        for (symbol, builder) in source_symbols {
            aggregate
                .entry(symbol.clone())
                .or_default()
                .push(&builder.finish(symbol));
        }
    }
    aggregate
        .into_iter()
        .map(|(symbol, builder)| builder.finish(symbol))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn push_timeline_sample(
    ts_us: i64,
    include_equal_allocations: bool,
    runtimes: &mut [TimelineSourceState],
    baselines: &BTreeMap<String, NavTotals>,
    strategy_baselines: &BTreeMap<(String, String), NavTotals>,
    selected_symbols: &[String],
    selected_symbol_set: &BTreeSet<String>,
    available_strategies: &[String],
    points: &mut sampling::Samples,
    points_by_symbol: &mut BTreeMap<String, sampling::Samples>,
    points_by_strategy: &mut BTreeMap<String, sampling::Samples>,
    prices: Option<&MinuteMarks>,
) -> Result<()> {
    for runtime in runtimes.iter_mut() {
        runtime.advance_allocations(ts_us, include_equal_allocations)?;
    }
    minute_marks::apply(prices, runtimes, selected_symbol_set, ts_us)?;
    if prices.is_some_and(MinuteMarks::collecting) {
        return Ok(());
    }
    let mut current_by_symbol = BTreeMap::<&str, (NavTotals, f64, f64)>::new();
    let mut gross_position_value_quote = 0.0;
    let mut net_position_value_quote = 0.0;
    for runtime in runtimes.iter() {
        for (market, state) in &runtime.states {
            let symbol = market.0.as_str();
            if !selected_symbol_set.contains(symbol) {
                continue;
            }
            let report = state.report(runtime.latest_marks.get(market).copied());
            let gross =
                report.long_position_value_quote.abs() + report.short_position_value_quote.abs();
            let net = report.net_position_value_quote;
            let (totals, symbol_gross, symbol_net) = current_by_symbol.entry(symbol).or_default();
            totals.add(report.totals);
            *symbol_gross += gross;
            *symbol_net += net;
            gross_position_value_quote += gross;
            net_position_value_quote += net;
        }
    }
    let current_by_strategy_symbol = timeline_totals_by_strategy_symbol(runtimes);
    let current_by_strategy = strategy_window_totals(
        &current_by_strategy_symbol,
        strategy_baselines,
        selected_symbol_set,
    );
    let mut portfolio_totals = NavTotals::default();
    for symbol in selected_symbols {
        let (totals, gross, net) = current_by_symbol
            .get(symbol.as_str())
            .copied()
            .unwrap_or_default();
        let totals = totals.difference(baselines.get(symbol).copied().unwrap_or_default());
        portfolio_totals.add(totals);
        if let Some(symbol_points) = points_by_symbol.get_mut(symbol) {
            symbol_points.push(NavTimelinePoint {
                ts_us,
                gross_position_value_quote: clean_zero(gross),
                net_position_value_quote: clean_zero(net),
                totals,
            });
        }
    }
    points.push(NavTimelinePoint {
        ts_us,
        gross_position_value_quote: clean_zero(gross_position_value_quote),
        net_position_value_quote: clean_zero(net_position_value_quote),
        totals: portfolio_totals.cleaned(),
    });
    for strategy in available_strategies {
        if let Some(strategy_points) = points_by_strategy.get_mut(strategy) {
            strategy_points.push(NavTimelinePoint {
                ts_us,
                gross_position_value_quote: 0.0,
                net_position_value_quote: 0.0,
                totals: current_by_strategy
                    .get(strategy.as_str())
                    .copied()
                    .unwrap_or_default()
                    .cleaned(),
            });
        }
    }
    Ok(())
}

fn next_timeline_tick(ts_us: i64, interval_us: i64) -> i64 {
    ts_us
        .div_euclid(interval_us)
        .saturating_add(1)
        .saturating_mul(interval_us)
}

pub fn strategy_from_from_key(from_key: &str) -> String {
    let Some(strategy) = from_key
        .strip_prefix(BATCH_EXEC_FROM_KEY_PREFIX)
        .or_else(|| from_key.strip_prefix(CHASE_EXEC_FROM_KEY_PREFIX))
    else {
        return UNATTRIBUTED_STRATEGY.to_string();
    };
    let valid = attribution::incident(strategy)
        || !strategy.is_empty()
            && strategy.len() <= 256
            && strategy
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if valid {
        strategy.to_string()
    } else {
        UNATTRIBUTED_STRATEGY.to_string()
    }
}

fn is_system_position_close(strategy: &str) -> bool {
    strategy.eq_ignore_ascii_case("system_position_close")
}

/// Strategies executing Manager-archived CTA targets, the only fills with a
/// theoretical counterpart. System closes, the BNB reserve hedge and derived
/// opening/residual/unattributed buckets are excluded.
pub fn is_cta_strategy(strategy: &str) -> bool {
    !matches!(
        strategy,
        INITIAL_POSITION_STRATEGY
            | UNALLOCATED_STRATEGY
            | UNATTRIBUTED_STRATEGY
            | crate::bnb_auto::HEDGE_STRATEGY
    ) && !is_system_position_close(strategy)
        && !attribution::incident(strategy)
}

fn strategy_window_totals<'a>(
    current_by_strategy_symbol: &'a BTreeMap<(String, String), NavTotals>,
    strategy_baselines: &'a BTreeMap<(String, String), NavTotals>,
    selected_symbol_set: &BTreeSet<String>,
) -> BTreeMap<&'a str, NavTotals> {
    let mut current_by_strategy = BTreeMap::<&str, NavTotals>::new();
    // A strategy with no state in a symbol at either boundary contributes zero.
    // Iterate actual keys in symbol order to preserve the original sums.
    for key in current_by_strategy_symbol
        .keys()
        .chain(strategy_baselines.keys())
        .collect::<BTreeSet<_>>()
    {
        if selected_symbol_set.contains(&key.1) {
            let current = current_by_strategy_symbol
                .get(key)
                .copied()
                .unwrap_or_default();
            let baseline = strategy_baselines.get(key).copied().unwrap_or_default();
            current_by_strategy
                .entry(&key.0)
                .or_default()
                .add(current.difference(baseline));
        }
    }
    current_by_strategy
}

/// Window change of the selected symbols' CTA strategy ledgers.
fn cta_window_totals(
    current: &BTreeMap<(String, String), NavTotals>,
    baselines: &BTreeMap<(String, String), NavTotals>,
    selected_symbols: &BTreeSet<String>,
) -> NavTotals {
    let mut totals = NavTotals::default();
    for key in current
        .keys()
        .chain(baselines.keys())
        .collect::<BTreeSet<_>>()
    {
        if is_cta_strategy(&key.0) && selected_symbols.contains(&key.1) {
            let current = current.get(key).copied().unwrap_or_default();
            totals.add(current.difference(baselines.get(key).copied().unwrap_or_default()));
        }
    }
    totals.cleaned()
}

#[cfg(test)]
fn push_or_replace_timeline_point(points: &mut Vec<NavTimelinePoint>, point: NavTimelinePoint) {
    if let Some(last) = points.last_mut()
        && last.ts_us == point.ts_us
    {
        *last = point;
    } else {
        points.push(point);
    }
}

#[cfg(test)]

fn downsample_timeline_points(
    points: Vec<NavTimelinePoint>,
    max_points: usize,
) -> Vec<NavTimelinePoint> {
    const VALUE_SELECTORS: [fn(&NavTimelinePoint) -> f64; 6] = [
        |point| point.totals.nav_change_before_fee_quote,
        |point| point.totals.nav_change_after_fee_quote,
        |point| point.totals.realized_pnl_before_fee_quote,
        |point| point.totals.floating_pnl_quote,
        |point| point.gross_position_value_quote,
        |point| point.net_position_value_quote,
    ];

    if points.len() <= max_points || max_points < 10 {
        return points;
    }
    let interior = &points[1..points.len() - 1];
    let bucket_count = ((max_points - 2) / (VALUE_SELECTORS.len() * 2)).max(1);
    let bucket_size = interior.len().div_ceil(bucket_count);
    let mut sampled = Vec::with_capacity(max_points);
    sampled.push(points[0]);
    for bucket in interior.chunks(bucket_size) {
        let mut extrema = Vec::with_capacity(VALUE_SELECTORS.len() * 2);
        for value in VALUE_SELECTORS {
            if let Some(point) = bucket.iter().min_by(|left, right| {
                value(left)
                    .partial_cmp(&value(right))
                    .unwrap_or(Ordering::Equal)
            }) {
                extrema.push(*point);
            }
            if let Some(point) = bucket.iter().max_by(|left, right| {
                value(left)
                    .partial_cmp(&value(right))
                    .unwrap_or(Ordering::Equal)
            }) {
                extrema.push(*point);
            }
        }
        extrema.sort_by_key(|point| point.ts_us);
        extrema.dedup_by_key(|point| point.ts_us);
        sampled.extend(extrema);
    }
    sampled.push(*points.last().expect("non-empty points"));
    sampled
}

fn select_sources<'a>(
    config: &'a AppConfig,
    selected_source_ids: &[String],
) -> Result<Vec<&'a SourceConfig>> {
    let requested = selected_source_ids
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if requested.len() != selected_source_ids.len() {
        bail!("selected source IDs contain duplicates");
    }
    if !requested.is_empty() {
        for source_id in &requested {
            let source = config
                .sources
                .iter()
                .find(|source| source.id == *source_id)
                .with_context(|| format!("selected source {} is not configured", source_id))?;
            if !source.enabled {
                bail!("selected source {} is disabled", source_id);
            }
        }
    }

    let selected = config
        .sources
        .iter()
        .filter(|source| {
            source.enabled && (requested.is_empty() || requested.contains(source.id.as_str()))
        })
        .collect::<Vec<_>>();
    if selected.is_empty() && !requested.is_empty() {
        bail!("no enabled sources selected for NAV reconstruction");
    }
    Ok(selected)
}

pub(crate) fn aggregate_source_reports(sources: Vec<SourceNavReport>) -> NavReport {
    let mut totals = NavTotals::default();
    let mut symbols = BTreeMap::<String, AggregateSymbolBuilder>::new();
    for source in &sources {
        totals.add(source.totals);
        for symbol in &source.symbols {
            symbols
                .entry(symbol.symbol.clone())
                .or_default()
                .push(symbol);
        }
    }
    let symbols = symbols
        .into_iter()
        .map(|(symbol, builder)| builder.finish(symbol))
        .collect();

    NavReport {
        valuation: "quantity_fifo",
        source_count: sources.len(),
        aggregate: AggregateNavReport {
            totals: totals.cleaned(),
            symbols,
        },
        sources,
    }
}

fn close_fifo(
    lots: &mut im::Vector<Lot>,
    close_price: f64,
    mut quantity: f64,
    direction: f64,
    inverse: bool,
) -> (f64, f64) {
    let mut realized_pnl = 0.0;
    while quantity > 0.0 {
        let Some(lot) = lots.front_mut() else {
            break;
        };
        let matched_quantity = quantity.min(lot.quantity);
        realized_pnl += direction * (close_price - lot.entry_price) * matched_quantity
            / if inverse { lot.entry_price } else { 1.0 };
        quantity -= matched_quantity;
        lot.quantity -= matched_quantity;
        if lot.quantity == 0.0 || (inverse && lot.quantity.abs() <= 1e-10) {
            lots.pop_front();
        }
    }
    (realized_pnl, quantity)
}

pub(crate) fn fifo_ts_us(event: &NavEvent) -> i64 {
    if event.update_ts_us > 0 {
        event.update_ts_us
    } else {
        event.event_ts_us
    }
}

fn validate_positive(value: f64, field: &str) -> Result<()> {
    if value.is_finite() && value > 0.0 {
        Ok(())
    } else {
        bail!("{field} must be finite and positive, got {value}")
    }
}

fn clean_zero(value: f64) -> f64 {
    if value.abs() < 1e-12 { 0.0 } else { value }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rocksdb::{ColumnFamilyDescriptor, DB, Options};

    use super::*;
    use crate::config::{DashboardConfig, DatabaseConfig, OrderConfigSettings};
    use crate::model::UNIFORM_ORDERS_CF;
    use crate::snapshot::{SnapshotPosition, StrategyPositionSnapshot, StrategySnapshotPosition};

    fn source(id: &str, fee_rate: Option<f64>) -> SourceConfig {
        SourceConfig {
            id: id.to_string(),
            account: id.to_string(),
            alias: None,
            venue: "multi-venue".to_string(),
            kind: Default::default(),
            rocksdb_path: PathBuf::from(format!("/tmp/{id}/persist_manager")),
            enabled: true,
            monitor_enabled: true,
            estimated_fee_rate: fee_rate,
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
        }
    }

    fn position_snapshot(
        source_id: &str,
        snapshot_ts_us: i64,
        quantity: f64,
        reference_price: Option<f64>,
    ) -> PositionSnapshot {
        PositionSnapshot {
            source_id: source_id.to_string(),
            snapshot_ts_us,
            positions: vec![SnapshotPosition {
                symbol: "BTCUSDT".to_string(),
                venue_code: 1,
                quantity,
                reference_price,
            }],
        }
    }

    fn strategy_position_snapshot(
        source_id: &str,
        snapshot_ts_us: i64,
        positions: Vec<(&str, &str, f64, f64)>,
    ) -> StrategyPositionSnapshot {
        StrategyPositionSnapshot {
            opening_restatement: None,
            source_id: source_id.to_string(),
            snapshot_ts_us,
            positions: positions
                .into_iter()
                .map(|(strategy_name, symbol, quantity, reference_price)| {
                    StrategySnapshotPosition {
                        strategy_name: strategy_name.to_string(),
                        symbol: symbol.to_string(),
                        venue_code: 1,
                        quantity,
                        reference_price,
                    }
                })
                .collect(),
        }
    }

    fn event(
        ts_us: i64,
        symbol: &str,
        venue_code: i16,
        side_code: i16,
        price: f64,
        quantity: f64,
    ) -> UniformOrderEvent {
        UniformOrderEvent {
            record_key: format!("{ts_us:020}"),
            event_ts_us: ts_us,
            recv_ts_us: ts_us,
            symbol: symbol.to_string(),
            create_ts_us: ts_us,
            update_ts_us: ts_us,
            signal_ts_us: ts_us,
            submit_ts_us: ts_us,
            local_ts_us: ts_us,
            market_ts_us: ts_us,
            client_order_id: ts_us,
            venue_code,
            venue: crate::model::venue_name(venue_code as u8),
            order_type_code: 1,
            order_type: "LIMIT".to_string(),
            side_code,
            side: if side_code == 1 { "BUY" } else { "SELL" }.to_string(),
            price,
            price_offset: 0.0,
            amount_initial: quantity,
            amount_update: quantity,
            status_code: 3,
            status: "FILLED".to_string(),
            from_key: Vec::new(),
            from_key_text: String::new(),
            bbo_spread: String::new(),
            signal_open: None,
            signal_hedge: None,
            fill_liquidity: None,
        }
    }

    fn encode_event(event: &UniformOrderEvent) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&event.recv_ts_us.to_le_bytes());
        payload.extend_from_slice(&(event.symbol.len() as u16).to_le_bytes());
        payload.extend_from_slice(event.symbol.as_bytes());
        for value in [
            event.create_ts_us,
            event.update_ts_us,
            event.signal_ts_us,
            event.submit_ts_us,
            event.local_ts_us,
            event.market_ts_us,
            event.client_order_id,
        ] {
            payload.extend_from_slice(&value.to_le_bytes());
        }
        payload.extend_from_slice(&[
            event.venue_code as u8,
            event.order_type_code as u8,
            event.side_code as u8,
        ]);
        for value in [
            event.price,
            event.price_offset,
            event.amount_initial,
            event.amount_update,
        ] {
            payload.extend_from_slice(&value.to_le_bytes());
        }
        payload.push(event.status_code as u8);
        payload.extend_from_slice(&(event.from_key.len() as u32).to_le_bytes());
        payload.extend_from_slice(&event.from_key);
        if let Some(role) = event.fill_liquidity {
            payload.extend_from_slice(&0_u16.to_le_bytes());
            payload.extend_from_slice(&[0; 83]);
            payload.push(match role {
                crate::model::FillLiquidity::Unknown => 0,
                crate::model::FillLiquidity::Maker => 1,
                crate::model::FillLiquidity::Taker => 2,
            });
        }
        payload
    }

    pub(super) fn event_at(
        record_ts_us: i64,
        fill_ts_us: i64,
        symbol: &str,
        venue_code: i16,
        side_code: i16,
        price: f64,
        quantity: f64,
    ) -> UniformOrderEvent {
        let mut event = event(record_ts_us, symbol, venue_code, side_code, price, quantity);
        event.update_ts_us = fill_ts_us;
        event
    }

    pub(super) fn strategy_event_at(
        record_ts_us: i64,
        fill_ts_us: i64,
        symbol: &str,
        venue_code: i16,
        side_code: i16,
        price: f64,
        quantity: f64,
        strategy: &str,
    ) -> UniformOrderEvent {
        let mut event = event_at(
            record_ts_us,
            fill_ts_us,
            symbol,
            venue_code,
            side_code,
            price,
            quantity,
        );
        event.from_key_text = format!("batch_exec:{strategy}");
        event.from_key = event.from_key_text.as_bytes().to_vec();
        event
    }

    fn open_uniform_orders_db(path: &std::path::Path) -> DB {
        let mut options = Options::default();
        options.create_if_missing(true);
        options.create_missing_column_families(true);
        DB::open_cf_descriptors(
            &options,
            path,
            vec![
                ColumnFamilyDescriptor::new("default", Options::default()),
                ColumnFamilyDescriptor::new(UNIFORM_ORDERS_CF, Options::default()),
            ],
        )
        .unwrap()
    }

    pub(super) fn write_events(path: &std::path::Path, events: &[UniformOrderEvent]) {
        let db = open_uniform_orders_db(path);
        let column_family = db.cf_handle(UNIFORM_ORDERS_CF).unwrap();
        for event in events {
            db.put_cf(
                column_family,
                event.record_key.as_bytes(),
                encode_event(event),
            )
            .unwrap();
        }
    }

    #[test]
    fn uniform_history_uses_owner_fills_and_invalidates_rewritten_generations() {
        use crate::model::FillLiquidity;

        let temp = tempfile::tempdir().unwrap();
        let mut source = source("trade01", Some(-0.0001));
        source.rocksdb_path = temp.path().to_owned();
        let config = app_config(vec![source.clone()]);
        let mut db = open_uniform_orders_db(temp.path());
        for name in [TRADE_UPDATES_CF, "rapidx_executions"] {
            db.create_cf(name, &Options::default()).unwrap();
            db.put_cf(db.cf_handle(name).unwrap(), b"bad", b"not a fill")
                .unwrap();
        }
        db.put(b"rapidx_uniform", b"not a repair marker").unwrap();

        let cf = db.cf_handle(UNIFORM_ORDERS_CF).unwrap();
        let mut fill = strategy_event_at(100, 90, "BTCUSDT", 1, 1, 100.0, 0.5, "alpha");
        let payload = |fill: &UniformOrderEvent| {
            let mut bytes = encode_event(fill);
            let provenance = serde_json::to_vec(&serde_json::json!({
                "logical_record_key": "00000000000000000100",
                "original_received_at_us": 100
            }))
            .unwrap();
            bytes.extend_from_slice(&(provenance.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&provenance);
            bytes
        };
        let physical_key = b"00000000000000001000";
        fill.fill_liquidity = Some(FillLiquidity::Unknown);
        db.put_cf(cf, physical_key, payload(&fill)).unwrap();
        let mut store = NavHistoryStore::default();
        let original = store.refresh(&config).unwrap();
        let frozen = &original["trade01"];
        assert_eq!(frozen.events.len(), 1);
        assert_eq!(frozen.events[0].record_key(), fill.record_key);
        assert_eq!(frozen.events[0].event_ts_us, 100);
        assert_eq!(
            frozen.events[0].fill_liquidity,
            Some(FillLiquidity::Unknown)
        );
        assert_eq!(
            daily::load_history_for(&source, frozen, None, None)
                .unwrap()
                .events,
            frozen.events,
        );

        fill.fill_liquidity = Some(FillLiquidity::Maker);
        let mut update = rocksdb::WriteBatch::default();
        update.put_cf(cf, physical_key, payload(&fill));
        update.put(b"uniform_orders_revision", 1_u64.to_be_bytes());
        db.write(update).unwrap();
        assert!(daily::load_history_for(&source, frozen, None, None).is_err());
        let state = store.sources.get_mut("trade01").unwrap();
        state.refresh_source_inner(&source, false).unwrap();
        assert!(state.full_rebuild_required);
        let refreshed = store.refresh(&config).unwrap();
        let new = &refreshed["trade01"];
        assert_eq!(new.events.len(), 1);
        assert_eq!(new.events[0].fill_liquidity, Some(FillLiquidity::Maker));
        assert_eq!(new.events[0].price, frozen.events[0].price);
        assert_eq!(new.events[0].amount_update, frozen.events[0].amount_update);
        assert_eq!(new.events[0].update_ts_us, frozen.events[0].update_ts_us);
        assert_eq!(
            frozen.events[0].fill_liquidity,
            Some(FillLiquidity::Unknown)
        );
    }

    #[test]
    fn rapidx_uniform_role_rewrite_reprices_one_fill_in_daily_fifo() {
        use crate::model::FillLiquidity;

        let temp = tempfile::tempdir().unwrap();
        let exec = temp.path().join("exec");
        let mut source = source_at("trade01", &exec, 0.0);
        source.maker_fee_rate = Some(-0.0001);
        source.taker_fee_rate = Some(0.0005);
        let config = app_config(vec![source.clone()]);
        let db = open_uniform_orders_db(&exec);
        let cf = db.cf_handle(UNIFORM_ORDERS_CF).unwrap();
        let key = b"00000000000000900000";
        let bytes = include_bytes!("testdata/rapidx_uniform.bin");
        let fill = decode_uniform_order(key, bytes).unwrap();
        assert_eq!(fill.record_key, "00000000000000090000:execution:a");
        assert_eq!(fill.event_ts_us, 90_000);
        assert_eq!(fill.update_ts_us, 100_000);
        assert_eq!(fill.from_key_text, "batch_exec:alpha");
        assert_eq!(fill.fill_liquidity, Some(FillLiquidity::Maker));
        assert_close(fill.price, 100.0);
        assert_close(fill.amount_update, 1.0);
        db.put_cf(cf, key, bytes).unwrap();

        let manager = crate::manager_db::ManagerDb::open(&temp.path().join("manager")).unwrap();
        let daily = Arc::new(daily::DailyFifoStore::open(manager).unwrap());
        let now = 10 * crate::funding_daily::DAY_US;
        let build = |store: &mut NavHistoryStore, previous: Option<&NavTimelineCache>| {
            NavTimelineCache::refresh_daily(
                config.clone(),
                Arc::default(),
                Arc::default(),
                &BTreeMap::new(),
                store,
                previous,
                daily.clone(),
                now,
            )
            .unwrap()
        };
        let mut store = NavHistoryStore::default();
        let first = build(&mut store, None);
        let request = timeline_request(90_000, now, vec![source.id.clone()], vec![]);
        let report = first.rebuild(request.clone(), true).unwrap();
        assert_eq!(report.summary.fill_count, 1);
        assert_close(report.summary.estimated_trading_fee_quote, -0.01);

        // Skip the fixed record fields, both variable-length strings, and the 83-byte signal BBO.
        let role_offset = 8
            + 2
            + fill.symbol.len()
            + 7 * 8
            + 3
            + 4 * 8
            + 1
            + 4
            + fill.from_key.len()
            + 2
            + fill.bbo_spread.len()
            + 83;
        let mut updated = bytes.to_vec();
        assert_eq!(updated[role_offset], 1);
        updated[role_offset] = 2;
        let mut batch = rocksdb::WriteBatch::default();
        batch.put_cf(cf, key, &updated);
        batch.put(b"uniform_orders_revision", 1_u64.to_be_bytes());
        db.write(batch).unwrap();
        let second = build(&mut store, Some(&first));
        let report = second.rebuild(request, true).unwrap();
        assert_eq!(report.summary.fill_count, 1);
        assert_close(report.summary.estimated_trading_fee_quote, 0.05);

        let provenance_offset = role_offset + 1;
        let mut provenance: serde_json::Value =
            serde_json::from_slice(&bytes[provenance_offset + 4..]).unwrap();
        provenance["legacy_role_absent"] = true.into();
        provenance["legacy_report_role"] = 2.into();
        let provenance = serde_json::to_vec(&provenance).unwrap();
        let mut legacy = bytes[..provenance_offset].to_vec();
        legacy.extend_from_slice(&(provenance.len() as u32).to_le_bytes());
        legacy.extend_from_slice(&provenance);
        let legacy = decode_uniform_order(key, &legacy).unwrap();
        assert_eq!(legacy.fill_liquidity, Some(FillLiquidity::Taker));
        assert_eq!(legacy.record_key, fill.record_key);
    }

    #[test]
    fn fill_only_maintenance_history_preserves_fifo_and_allocation() {
        let temp = tempfile::tempdir().unwrap();
        let mut source = source("trade01", Some(-0.0001));
        source.rocksdb_path = temp.path().to_owned();
        let mut maker = strategy_event_at(200, 200, "BTCUSDT", 1, 1, 100.0, 0.7, "alpha");
        maker.fill_liquidity = Some(crate::model::FillLiquidity::Maker);
        write_events(
            temp.path(),
            &[
                strategy_event_at(100, 100, "BTCUSDT", 1, 1, 100.0, 0.0, "alpha"),
                maker,
                strategy_event_at(300, 300, "BTCUSDT", 1, 2, 110.0, 0.2, "alpha"),
                strategy_event_at(
                    400,
                    400,
                    "BTCUSDT",
                    1,
                    2,
                    120.0,
                    0.1,
                    "SYSTEM_POSITION_CLOSE",
                ),
            ],
        );
        let config = app_config(vec![source]);
        let full = load_nav_source_histories(&config, &[]).unwrap();
        let fills = load_nav_source_fill_histories(&config, &[], &[]).unwrap();
        assert_eq!(full["trade01"].events.len(), 3);
        assert_eq!(fills["trade01"].events.len(), 3);
        let strategies = Arc::new(BTreeMap::from([(
            "trade01".into(),
            strategy_position_snapshot("trade01", 150, vec![("alpha", "BTCUSDT", 2.0, 90.0)]),
        )]));
        let build = |histories| {
            NavTimelineCache::build(
                config.clone(),
                Arc::new(BTreeMap::new()),
                strategies.clone(),
                Arc::new(histories),
            )
            .unwrap()
        };
        let full = build(full);
        let fills = build(fills);
        assert_eq!(
            serde_json::to_value(full.allocation_audit("trade01", 500).unwrap()).unwrap(),
            serde_json::to_value(fills.allocation_audit("trade01", 500).unwrap()).unwrap()
        );
        let request = NavTimelineRequest {
            start_ts_us: Some(150),
            end_ts_us: 500,
            selected_source_ids: vec!["trade01".into()],
            selected_symbols: vec![],
            max_points: 100,
            tick_interval_us: None,
        };
        assert_eq!(
            full.rebuild(request.clone(), true).unwrap(),
            fills.rebuild(request.clone(), true).unwrap()
        );
        write_events(
            temp.path(),
            &[strategy_event_at(
                450, 450, "ETHUSDT", 1, 1, 200.0, 3.0, "beta",
            )],
        );
        let scoped =
            build(load_nav_source_fill_histories(&config, &[], &["BTCUSDT".into()]).unwrap());
        assert_eq!(
            fills.rebuild(request.clone(), true).unwrap(),
            scoped.rebuild(request, true).unwrap()
        );
        // Filtering lifecycle rows must not hide corrupt fill quantities.
        write_events(
            temp.path(),
            &[strategy_event_at(
                460, 460, "BTCUSDT", 1, 1, 100.0, -1.0, "alpha",
            )],
        );
        for histories in [
            load_nav_source_histories(&config, &[]).unwrap(),
            load_nav_source_fill_histories(&config, &[], &["BTCUSDT".into()]).unwrap(),
        ] {
            assert!(
                NavTimelineCache::build(
                    config.clone(),
                    Arc::new(BTreeMap::new()),
                    strategies.clone(),
                    Arc::new(histories),
                )
                .is_err()
            );
        }
    }

    fn write_raw_uniform_record(path: &std::path::Path, record_key: &str, payload: &[u8]) {
        let db = open_uniform_orders_db(path);
        let column_family = db.cf_handle(UNIFORM_ORDERS_CF).unwrap();
        db.put_cf(column_family, record_key.as_bytes(), payload)
            .unwrap();
    }

    pub(super) fn app_config(sources: Vec<SourceConfig>) -> AppConfig {
        AppConfig {
            mode: Default::default(),
            accounts: Default::default(),
            database: DatabaseConfig {
                url_env: "CTA_NAV_TEST_DATABASE_URL_MUST_NOT_BE_READ".to_string(),
                max_connections: 1,
            },
            dashboard: DashboardConfig::default(),
            order_config: OrderConfigSettings::default(),
            redis: crate::config::RedisSettings::default(),
            kline: crate::config::KlineConfig::default(),
            monitor: crate::config::MonitorConfig::default(),
            treasury: crate::config::TreasuryConfig::default(),
            funding: Default::default(),
            funding_rates: Default::default(),
            archive: Default::default(),
            sources,
        }
    }

    pub(super) fn source_at(id: &str, path: &std::path::Path, fee_rate: f64) -> SourceConfig {
        SourceConfig {
            kind: Default::default(),
            rocksdb_path: path.to_path_buf(),
            ..source(id, Some(fee_rate))
        }
    }

    fn timeline_request(
        start_ts_us: i64,
        end_ts_us: i64,
        selected_source_ids: Vec<String>,
        selected_symbols: Vec<String>,
    ) -> NavTimelineRequest {
        NavTimelineRequest {
            start_ts_us: Some(start_ts_us),
            end_ts_us,
            selected_source_ids,
            selected_symbols,
            max_points: 3_000,
            tick_interval_us: None,
        }
    }

    fn estimate(events: Vec<UniformOrderEvent>) -> SourceNavReport {
        estimate_source_events(&source("trade01", Some(0.0)), events, &BTreeMap::new()).unwrap()
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "actual={actual}, expected={expected}"
        );
    }

    #[test]
    fn inverse_fifo_closes_equal_contract_face_at_different_prices() {
        let report = estimate(vec![
            event(1, "BTCUSD", 14, 1, 50000.0, 100.0 / 50000.0),
            event(2, "BTCUSD", 14, 2, 60000.0, 100.0 / 60000.0),
        ]);
        let venue = &report.symbols[0].venues[0];
        assert_close(venue.totals.realized_pnl_before_fee_quote, 20.0);
        assert_close(venue.totals.floating_pnl_quote, 0.0);
        assert_close(venue.long_quantity, 0.0);
        assert_close(venue.short_quantity, 0.0);
        assert_close(venue.totals.volume_quote, 200.0);
    }

    #[test]
    fn inverse_fifo_revalues_base_quantity_and_handles_short_reversal() {
        let mut fifo = QuantityFifo {
            inverse: true,
            ..Default::default()
        };
        fifo.apply_fill(Side::Sell, 50000.0, 200.0 / 50000.0);
        assert_close(fifo.short_quantity(40000.0), 200.0 / 40000.0);
        assert_close(fifo.floating_pnl(40000.0), 40.0);
        fifo.apply_fill(Side::Buy, 40000.0, 300.0 / 40000.0);
        assert_close(fifo.realized_pnl, 40.0);
        assert_close(fifo.short_quantity(60000.0), 0.0);
        assert_close(fifo.long_quantity(60000.0), 100.0 / 60000.0);
        assert_close(fifo.floating_pnl(60000.0), 50.0);
        let snapshot = VenueState::from_initial_position(
            14,
            "BINANCE_COIN_FUTURES".to_string(),
            100.0 / 50000.0,
            50000.0,
            InitialReferencePriceSource::Configured,
        );
        assert_close(snapshot.fifo.long_quantity(60000.0), 100.0 / 60000.0);
    }

    #[test]
    fn quantity_fifo_closes_oldest_lots_and_handles_reversal() {
        let report = estimate(vec![
            event(1, "BTCUSDT", 1, 1, 100.0, 10.0),
            event(2, "BTCUSDT", 1, 2, 110.0, 15.0),
            event(3, "BTCUSDT", 1, 1, 90.0, 2.0),
        ]);
        let venue = &report.symbols[0].venues[0];

        assert_close(venue.totals.realized_pnl_before_fee_quote, 140.0);
        assert_close(venue.totals.floating_pnl_quote, 60.0);
        assert_close(venue.totals.nav_change_before_fee_quote, 200.0);
        assert_close(venue.long_quantity, 0.0);
        assert_close(venue.short_quantity, 3.0);
    }

    #[test]
    fn estimates_fees_on_every_fill_and_reports_before_and_after_fee() {
        let report = estimate_source_events(
            &source("trade01", Some(0.001)),
            vec![
                event(1, "BTCUSDT", 1, 1, 100.0, 1.0),
                event(2, "BTCUSDT", 1, 2, 110.0, 1.0),
            ],
            &BTreeMap::new(),
        )
        .unwrap();

        assert_close(report.totals.volume_quote, 210.0);
        assert_close(report.totals.realized_pnl_before_fee_quote, 10.0);
        assert_close(report.totals.estimated_trading_fee_quote, 0.21);
        assert_close(report.totals.realized_pnl_after_fee_quote, 9.79);
        assert_close(report.totals.nav_change_after_fee_quote, 9.79);
    }

    #[test]
    fn quote_fees_separate_mixed_fills_and_refresh_cached_account_and_strategy_nav() {
        use crate::config::QuoteFeeRates;
        use crate::model::FillLiquidity;
        let mut config = app_config(vec![
            source("trade01", Some(0.0001)),
            source("trade02", Some(0.0001)),
        ]);
        for source in &mut config.sources {
            source.taker_fee_rate = Some(0.0003);
        }
        let mut fills = Vec::new();
        for (i, (symbol, role)) in [
            ("BTCUSDT", FillLiquidity::Maker),
            ("BTCUSDT", FillLiquidity::Taker),
            ("BTCUSDC", FillLiquidity::Maker),
            ("BTCUSDC", FillLiquidity::Taker),
        ]
        .into_iter()
        .enumerate()
        {
            let ts = (i as i64 + 1) * CHECKPOINT_US;
            let mut fill = strategy_event_at(ts, ts, symbol, 1, 1, 100.0, 1.0, "alpha");
            fill.fill_liquidity = Some(role);
            fills.push(fill);
        }
        let history = NavSourceHistory {
            events: fills.iter().cloned().map(Arc::<NavEvent>::from).collect(),
            ..Default::default()
        };
        let histories = Arc::new(BTreeMap::from([
            ("trade01".into(), history.clone()),
            ("trade02".into(), history.clone()),
        ]));
        let snapshots = Arc::new(BTreeMap::new());
        let strategies = Arc::new(BTreeMap::new());
        let before = NavTimelineCache::build(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            histories.clone(),
        )
        .unwrap();
        config.sources[0].quote_fee_rates.insert(
            "USDC".into(),
            QuoteFeeRates {
                maker_fee_rate: 0.0,
                taker_fee_rate: 0.000165,
                theoretical_twap_fee_rate: 0.0000825,
            },
        );
        let after = NavTimelineCache::refresh(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            histories.clone(),
            Some(&before),
        )
        .unwrap();
        let direct =
            estimate_source_events(&config.sources[0], fills.clone(), &BTreeMap::new()).unwrap();
        assert_close(direct.totals.estimated_trading_fee_quote, 0.0565);
        assert_close(
            direct
                .symbols
                .iter()
                .find(|s| s.symbol == "BTCUSDT")
                .unwrap()
                .totals
                .estimated_trading_fee_quote,
            0.04,
        );
        assert_close(
            direct
                .symbols
                .iter()
                .find(|s| s.symbol == "BTCUSDC")
                .unwrap()
                .totals
                .estimated_trading_fee_quote,
            0.0165,
        );
        // Acquisition-cost factual fees use this same history helper.
        assert_close(
            history
                .estimated_fee_quote(&config.sources[0], &history.events[2])
                .unwrap(),
            0.0,
        );
        assert_close(
            history
                .estimated_fee_quote(&config.sources[0], &history.events[3])
                .unwrap(),
            0.0165,
        );
        for allocation in [false, true] {
            let key = ("trade01".into(), allocation);
            assert!(!Arc::ptr_eq(&before.sources[&key], &after.sources[&key]));
            assert!(Arc::ptr_eq(
                &before.sources[&("trade02".into(), allocation)],
                &after.sources[&("trade02".into(), allocation)]
            ));
            let request = timeline_request(
                CHECKPOINT_US,
                5 * CHECKPOINT_US,
                vec!["trade01".into()],
                Vec::new(),
            );
            let old = before.rebuild(request.clone(), allocation).unwrap();
            let new = after.rebuild(request, allocation).unwrap();
            assert_close(old.summary.estimated_trading_fee_quote, 0.08);
            assert_close(new.summary.estimated_trading_fee_quote, 0.0565);
            assert_close(
                new.strategy_points
                    .iter()
                    .map(|s| s.summary.estimated_trading_fee_quote)
                    .sum(),
                0.0565,
            );
            assert_close(
                old.summary.nav_change_before_fee_quote,
                new.summary.nav_change_before_fee_quote,
            );
        }
        assert_refreshed_cache_matches_full(&after, &config, &snapshots, &strategies, &histories);
    }

    #[test]
    fn applies_maker_rebate_and_taker_cost_by_liquidity_role() {
        let mut source = source("trade01", Some(0.0));
        source.maker_fee_rate = Some(-0.00005);
        source.taker_fee_rate = Some(0.000146);
        let events = vec![
            event(1, "BTCUSDT", 1, 1, 100.0, 1.0),
            event(2, "BTCUSDT", 1, 2, 110.0, 1.0),
        ];
        let liquidity: LiquidityByOrder = [
            ((CompactString::from("BTCUSDT"), 1, 1), LiquidityRole::Maker),
            ((CompactString::from("BTCUSDT"), 1, 2), LiquidityRole::Taker),
        ]
        .into_iter()
        .collect();
        let report = estimate_source_events_with_snapshot_and_liquidity(
            &source,
            events,
            &BTreeMap::new(),
            None,
            &liquidity,
        )
        .unwrap();

        assert_eq!(report.totals.maker_fill_count, 1);
        assert_eq!(report.totals.taker_fill_count, 1);
        assert_close(report.totals.maker_volume_quote, 100.0);
        assert_close(report.totals.taker_volume_quote, 110.0);
        assert_close(report.totals.estimated_trading_fee_quote, 0.01106);
    }

    #[test]
    fn uniform_fill_roles_preserve_mixed_liquidity_on_the_same_order() {
        use crate::model::FillLiquidity;

        let mut source = source("trade01", Some(0.0));
        source.maker_fee_rate = Some(-0.00005);
        source.taker_fee_rate = Some(0.000146);
        let mut maker = event(1, "BTCUSDT", 1, 1, 100.0, 1.0);
        maker.client_order_id = 42;
        maker.fill_liquidity = Some(FillLiquidity::Maker);
        let mut taker = event(2, "BTCUSDT", 1, 1, 110.0, 1.0);
        taker.client_order_id = 42;
        taker.fill_liquidity = Some(FillLiquidity::Taker);
        let conflicting_index = [(
            (CompactString::from("BTCUSDT"), 1, 42),
            LiquidityRole::Unknown,
        )]
        .into_iter()
        .collect();
        let report = estimate_source_events_with_snapshot_and_liquidity(
            &source,
            vec![maker, taker],
            &BTreeMap::new(),
            None,
            &conflicting_index,
        )
        .unwrap();

        assert_eq!(report.totals.maker_fill_count, 1);
        assert_eq!(report.totals.taker_fill_count, 1);
        assert_eq!(report.totals.unknown_liquidity_fill_count, 0);
        assert_close(report.totals.maker_volume_quote, 100.0);
        assert_close(report.totals.taker_volume_quote, 110.0);
        assert_close(report.totals.estimated_trading_fee_quote, 0.01106);
    }

    #[test]
    fn funding_discovers_decoded_usd_m_orders_and_earliest_creation_time() {
        let temp = tempfile::tempdir().unwrap();
        let source = source_at("funding-discovery", temp.path(), 0.0);
        let mut later_update = event(10, "BTCUSDT", 1, 1, 100.0, 1.0);
        later_update.create_ts_us = 12;
        later_update.update_ts_us = 120;
        let mut earlier_update = event(20, "BTCUSDT", 1, 1, 100.0, 1.0);
        earlier_update.create_ts_us = 15;
        earlier_update.update_ts_us = 110;
        let mut legacy_order = event(30, "ETHUSDC", 1, 1, 100.0, 0.0);
        legacy_order.create_ts_us = 0;
        write_events(
            temp.path(),
            &[
                later_update,
                earlier_update,
                legacy_order,
                event(40, "XRPUSDT", 0, 1, 100.0, 1.0),
                event(50, "SOLUSDT", 3, 1, 100.0, 1.0),
                event(60, "BTCUSD_PERP", 14, 1, 100.0, 1.0),
                event(70, "BTCUSD", 1, 1, 100.0, 1.0),
                event(0, "BNBUSDT", 1, 1, 100.0, 1.0),
            ],
        );
        let history = load_source_history(&source).unwrap();
        assert!(history.events.iter().any(|event| {
            event.symbol.as_str() == "BTCUSDT" && event.venue() == "BinanceFutures"
        }));
        assert_eq!(
            history.funding_symbols(),
            BTreeMap::from([("BTCUSDT".into(), 12), ("ETHUSDC".into(), 30)])
        );
    }

    #[test]
    fn uniform_only_history_keeps_canceled_fill_and_explicit_unknown() {
        use crate::model::FillLiquidity;

        let temp = tempfile::tempdir().unwrap();
        let mut source = source_at("trade01", temp.path(), 0.0);
        source.maker_fee_rate = Some(-0.0001);
        source.taker_fee_rate = Some(0.0005);
        let mut canceled = event(1, "BTCUSDT", 1, 1, 100.0, 0.4);
        canceled.status_code = 4;
        canceled.status = "CANCELED".to_string();
        canceled.fill_liquidity = Some(FillLiquidity::Unknown);
        let mut maker = event(2, "BTCUSDT", 1, 1, 100.0, 0.6);
        maker.fill_liquidity = Some(FillLiquidity::Maker);
        let legacy = event(3, "BTCUSDT", 1, 1, 100.0, 1.0);
        write_events(temp.path(), &[canceled.clone(), maker, legacy]);
        let history = load_source_history(&source).unwrap();
        assert_eq!(history.events.len(), 3);
        assert!(history.liquidity_by_order.is_empty());
        assert_eq!(
            history.liquidity_role_name(&NavEvent::from(canceled.clone())),
            "unclassified"
        );
        assert_close(
            history
                .estimated_fee_quote(&source, &NavEvent::from(canceled.clone()))
                .unwrap(),
            0.02,
        );

        let report = estimate_source_events_with_snapshot_and_liquidity(
            &source,
            history.events.iter().cloned(),
            &BTreeMap::new(),
            None,
            &history.liquidity_by_order,
        )
        .unwrap();
        assert_eq!(report.totals.fill_count, 3);
        assert_eq!(report.totals.maker_fill_count, 2);
        assert_eq!(report.totals.unknown_liquidity_fill_count, 1);
        assert_close(report.totals.volume_quote, 200.0);
        assert_close(report.totals.estimated_trading_fee_quote, 0.004);
        assert_close(report.symbols[0].venues[0].net_quantity, 2.0);

        let guessed_maker = [((CompactString::from("BTCUSDT"), 1, 1), LiquidityRole::Maker)]
            .into_iter()
            .collect();
        assert_eq!(
            liquidity_role_for_event(&NavEvent::from(canceled), &guessed_maker),
            LiquidityRole::Unknown
        );
    }

    #[test]
    fn internal_cross_fill_counts_position_with_zero_fee() {
        let mut source = source("trade01", Some(0.0));
        source.maker_fee_rate = Some(0.0001);
        source.taker_fee_rate = Some(0.0005);
        let mut cross = event(1, "BTCUSDT", 1, 1, 100.0, 0.4);
        cross.order_type_code = INTERNAL_CROSS_ORDER_TYPE_CODE;
        cross.order_type = "INTERNAL_CROSS".to_string();
        cross.fill_liquidity = Some(crate::model::FillLiquidity::Unknown);
        let report = estimate_source_events_with_snapshot_and_liquidity(
            &source,
            vec![cross],
            &BTreeMap::new(),
            None,
            &LiquidityByOrder::new(),
        )
        .unwrap();

        assert_eq!(report.totals.fill_count, 1);
        assert_eq!(report.totals.unknown_liquidity_fill_count, 1);
        assert_close(report.totals.unknown_liquidity_volume_quote, 40.0);
        assert_close(report.totals.estimated_trading_fee_quote, 0.0);
        assert_close(report.symbols[0].venues[0].net_quantity, 0.4);
    }

    #[test]
    fn initial_position_seeds_fifo_without_volume_or_fee() {
        let source = source("trade01", Some(0.001));
        let snapshot = position_snapshot("trade01", 1, -2.0, Some(100.0));
        let report = estimate_source_events_with_snapshot(
            &source,
            vec![event(2, "BTCUSDT", 1, 1, 110.0, 1.0)],
            &BTreeMap::new(),
            Some(&snapshot),
        )
        .unwrap();
        let venue = &report.symbols[0].venues[0];

        assert_eq!(report.initial_position_count, 1);
        assert_eq!(report.initial_position_snapshot_ts_us, Some(1));
        assert_close(venue.initial_quantity, -2.0);
        assert_eq!(venue.initial_reference_price, Some(100.0));
        assert_eq!(
            venue.initial_reference_price_source,
            Some(InitialReferencePriceSource::Configured)
        );
        assert_close(venue.net_quantity, -1.0);
        assert_close(venue.totals.volume_quote, 110.0);
        assert_close(venue.totals.estimated_trading_fee_quote, 0.11);
        assert_close(venue.totals.realized_pnl_before_fee_quote, -10.0);
        assert_close(venue.totals.floating_pnl_quote, -10.0);
        assert_close(venue.totals.nav_change_before_fee_quote, -20.0);
    }

    #[test]
    fn initial_position_defaults_reference_to_first_fill_price() {
        let source = source("trade01", Some(0.0));
        let snapshot = position_snapshot("trade01", 1, 2.0, None);
        let report = estimate_source_events_with_snapshot(
            &source,
            vec![
                event(2, "BTCUSDT", 1, 2, 120.0, 1.0),
                event(3, "BTCUSDT", 1, 2, 130.0, 1.0),
            ],
            &BTreeMap::new(),
            Some(&snapshot),
        )
        .unwrap();
        let venue = &report.symbols[0].venues[0];

        assert_eq!(venue.initial_reference_price, Some(120.0));
        assert_eq!(
            venue.initial_reference_price_source,
            Some(InitialReferencePriceSource::FirstFill)
        );
        assert_close(venue.totals.realized_pnl_before_fee_quote, 10.0);
        assert_close(venue.net_quantity, 0.0);
    }

    #[test]
    fn configured_initial_reference_supports_a_snapshot_without_later_fills() {
        let source = source("trade01", Some(0.0));
        let snapshot = position_snapshot("trade01", 1, -2.0, Some(100.0));
        let report = estimate_source_events_with_snapshot(
            &source,
            Vec::new(),
            &BTreeMap::new(),
            Some(&snapshot),
        )
        .unwrap();
        let venue = &report.symbols[0].venues[0];

        assert_eq!(venue.mark_price_source, MarkPriceSource::InitialSnapshot);
        assert_eq!(venue.first_fill_ts_us, None);
        assert_eq!(venue.last_fill_ts_us, None);
        assert_close(venue.net_quantity, -2.0);
        assert_close(venue.totals.nav_change_before_fee_quote, 0.0);
    }

    #[test]
    fn initial_position_without_reference_requires_a_later_fill() {
        let source = source("trade01", Some(0.0));
        let snapshot = position_snapshot("trade01", 1, -2.0, None);
        assert!(
            estimate_source_events_with_snapshot(
                &source,
                Vec::new(),
                &BTreeMap::new(),
                Some(&snapshot)
            )
            .unwrap_err()
            .to_string()
            .contains("needs reference_price")
        );
    }

    #[test]
    fn snapshot_excludes_earlier_rocksdb_events() {
        let source = source("trade01", Some(0.0));
        let snapshot = position_snapshot("trade01", 2, -2.0, Some(100.0));
        let report = estimate_source_events_with_snapshot(
            &source,
            vec![
                event(1, "BTCUSDT", 1, 2, 90.0, 5.0),
                event(3, "BTCUSDT", 1, 1, 110.0, 1.0),
            ],
            &BTreeMap::new(),
            Some(&snapshot),
        )
        .unwrap();

        assert_eq!(report.ignored_at_or_before_snapshot_event_count, 1);
        assert_close(report.symbols[0].net_quantity, -1.0);
    }

    #[test]
    fn spot_and_perpetual_fifo_realize_independently_then_sum() {
        // Opposite initial legs must stay open until their own market closes.
        let report = estimate(vec![
            event(1, "BTCUSDT", 0, 1, 100.0, 2.0),
            event(2, "BTCUSDT", 1, 2, 120.0, 2.0),
            event(3, "BTCUSDT", 0, 1, 105.0, 1.0),
            event(4, "BTCUSDT", 1, 1, 110.0, 1.0),
            event(5, "BTCUSDT", 0, 2, 115.0, 2.5),
        ]);
        let spot = report
            .symbols
            .iter()
            .flat_map(|s| &s.venues)
            .find(|v| v.venue_code == 0)
            .unwrap();
        let perp = report
            .symbols
            .iter()
            .flat_map(|s| &s.venues)
            .find(|v| v.venue_code == 1)
            .unwrap();
        assert_close(spot.totals.realized_pnl_before_fee_quote, 35.0);
        assert_close(perp.totals.realized_pnl_before_fee_quote, 10.0);
        assert_close(report.totals.realized_pnl_before_fee_quote, 45.0);
        assert_close(report.totals.floating_pnl_quote, 15.0);
    }

    #[test]
    fn venue_fifos_never_match_each_other() {
        let report = estimate(vec![
            event(1, "BTCUSDT", 1, 1, 100.0, 1.0),
            event(2, "BTCUSDT", 3, 2, 110.0, 1.0),
        ]);
        let symbol = &report.symbols[0];

        assert_eq!(symbol.venue_count, 2);
        assert_close(symbol.totals.realized_pnl_before_fee_quote, 0.0);
        assert_close(symbol.long_quantity, 1.0);
        assert_close(symbol.short_quantity, 1.0);
        assert_close(symbol.net_quantity, 0.0);
    }

    #[test]
    fn symbols_never_match_each_other() {
        let report = estimate(vec![
            event(1, "BTCUSDT", 1, 1, 100.0, 1.0),
            event(2, "ETHUSDT", 1, 2, 110.0, 1.0),
        ]);

        assert_eq!(report.symbols.len(), 2);
        assert_close(report.totals.realized_pnl_before_fee_quote, 0.0);
    }

    #[test]
    fn latest_fill_price_marks_each_venue_by_default() {
        let report = estimate(vec![
            event(1, "BTCUSDT", 1, 1, 100.0, 1.0),
            event(2, "BTCUSDT", 1, 1, 120.0, 1.0),
        ]);
        let venue = &report.symbols[0].venues[0];

        assert_close(venue.mark_price, 120.0);
        assert_eq!(venue.mark_price_source, MarkPriceSource::LatestFill);
        assert_close(venue.totals.floating_pnl_quote, 20.0);
    }

    #[test]
    fn fifo_uses_trade_update_time_instead_of_persistence_order() {
        let mut later_buy_persisted_first = event(1, "BTCUSDT", 1, 1, 200.0, 1.0);
        later_buy_persisted_first.update_ts_us = 2;
        let mut earlier_buy_persisted_second = event(2, "BTCUSDT", 1, 1, 100.0, 1.0);
        earlier_buy_persisted_second.update_ts_us = 1;
        let sell = event(3, "BTCUSDT", 1, 2, 150.0, 1.0);

        let report = estimate(vec![
            later_buy_persisted_first,
            earlier_buy_persisted_second,
            sell,
        ]);
        let venue = &report.symbols[0].venues[0];

        assert_close(venue.totals.realized_pnl_before_fee_quote, 50.0);
        assert_close(venue.long_quantity, 1.0);
        assert_close(venue.totals.floating_pnl_quote, -50.0);
    }

    #[test]
    fn explicit_mark_override_revalues_open_lots() {
        let mut marks = VenueMarkOverrides::new();
        marks.insert(("BTCUSDT".to_string(), 1), 130.0);
        let report = estimate_source_events(
            &source("trade01", Some(0.0)),
            vec![
                event(1, "BTCUSDT", 1, 1, 100.0, 1.0),
                event(2, "BTCUSDT", 1, 1, 120.0, 1.0),
            ],
            &marks,
        )
        .unwrap();
        let venue = &report.symbols[0].venues[0];

        assert_eq!(venue.mark_price_source, MarkPriceSource::Override);
        assert_close(venue.totals.floating_pnl_quote, 40.0);
    }

    #[test]
    fn source_fifos_never_match_during_aggregation() {
        let trade01 = estimate_source_events(
            &source("trade01", Some(0.0)),
            vec![event(1, "BTCUSDT", 1, 1, 100.0, 1.0)],
            &BTreeMap::new(),
        )
        .unwrap();
        let trade02 = estimate_source_events(
            &source("trade02", Some(0.0)),
            vec![event(1, "BTCUSDT", 1, 2, 110.0, 1.0)],
            &BTreeMap::new(),
        )
        .unwrap();
        let report = aggregate_source_reports(vec![trade01, trade02]);
        let symbol = &report.aggregate.symbols[0];

        assert_eq!(symbol.source_count, 2);
        assert_close(symbol.totals.realized_pnl_before_fee_quote, 0.0);
        assert_close(symbol.long_quantity, 1.0);
        assert_close(symbol.short_quantity, 1.0);
    }

    #[test]
    fn ignores_non_fill_events_but_rejects_invalid_fill_data() {
        let mut no_fill = event(1, "BTCUSDT", 1, 1, 0.0, 0.0);
        no_fill.status = "NEW".to_string();
        let report = estimate(vec![no_fill]);
        assert_eq!(report.order_event_count, 1);
        assert_eq!(report.ignored_non_fill_event_count, 1);
        assert!(report.symbols.is_empty());

        let invalid = event(1, "BTCUSDT", 1, 1, f64::NAN, 1.0);
        assert!(
            estimate_source_events(
                &source("trade01", Some(0.0)),
                vec![invalid],
                &BTreeMap::new()
            )
            .is_err()
        );
    }

    #[test]
    fn nav_requires_a_valid_configured_fee_rate() {
        assert!(
            estimate_source_events(&source("trade01", None), Vec::new(), &BTreeMap::new())
                .unwrap_err()
                .to_string()
                .contains("maker_fee_rate")
        );
        assert!(
            estimate_source_events(
                &source("trade01", Some(-0.001)),
                Vec::new(),
                &BTreeMap::new()
            )
            .is_ok()
        );
    }

    pub(super) fn minute_mark_fixture(events: Vec<UniformOrderEvent>) -> NavTimelineCache {
        let history = NavSourceHistory {
            events: events.into_iter().map(Arc::<NavEvent>::from).collect(),
            ..Default::default()
        };
        NavTimelineCache::build(
            app_config(vec![source("trade01", Some(0.001))]),
            Arc::new(BTreeMap::new()),
            Arc::new(BTreeMap::new()),
            Arc::new(BTreeMap::from([("trade01".into(), history)])),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn long_timelines_replay_local_rocksdb_without_candles() {
        for days in [60, 90] {
            assert_long_timeline_replays_local_rocksdb(days).await;
        }
    }

    async fn assert_long_timeline_replays_local_rocksdb(days: i64) {
        let dir = tempfile::tempdir().unwrap();
        let day = crate::funding_rates::DAY_US;
        let end = crate::kline::now_us() - 60_000_000;
        let start = end - days * day;
        let mut selected = source_at("trade01", &dir.path().join("exec-a"), 0.001);
        selected.venue = "binance-futures".into();
        let mut other = source_at("trade02", &dir.path().join("exec-b"), 0.001);
        other.venue = "binance-futures".into();
        write_events(
            &selected.rocksdb_path,
            &[
                strategy_event_at(start, start, "BTCUSDT", 1, 1, 100.0, 2.0, "alpha"),
                strategy_event_at(
                    start + 20 * day,
                    start + 20 * day,
                    "BTCUSDT",
                    1,
                    2,
                    110.0,
                    1.0,
                    "alpha",
                ),
                strategy_event_at(end - day, end - day, "BTCUSDT", 1, 2, 120.0, 0.5, "alpha"),
            ],
        );
        write_events(
            &other.rocksdb_path,
            &[strategy_event_at(
                start, start, "BTCUSDT", 1, 1, 1000.0, 100.0, "alpha",
            )],
        );
        let config = app_config(vec![selected, other]);
        let histories = load_nav_source_histories(&config, &[]).unwrap();
        let cache = Arc::new(
            NavTimelineCache::build(
                config,
                Arc::new(BTreeMap::new()),
                Arc::new(BTreeMap::new()),
                Arc::new(histories),
            )
            .unwrap(),
        );
        let db = crate::manager_db::ManagerDb::open(&dir.path().join("manager")).unwrap();
        let store = Arc::new(crate::kline::KlineStore::from_db(db, Default::default()).unwrap());
        for allocation in [false, true] {
            for from in [Some(start), None] {
                let request = NavTimelineRequest {
                    start_ts_us: from,
                    ..timeline_request(start, end, vec!["trade01".into()], vec![])
                };
                let report = cache
                    .rebuild_available(request.clone(), allocation, store.clone())
                    .await
                    .unwrap();
                assert_eq!(
                    report.as_ref(),
                    cache.rebuild(request.clone(), allocation).unwrap().as_ref()
                );
                assert_eq!(report.valuation, "quantity_fifo_window_delta");
                assert_eq!(report.start_ts_us, start);
                assert_eq!(report.end_ts_us, end);
                assert_eq!(report.summary.fill_count, 3);
                assert_close(report.summary.realized_pnl_before_fee_quote, 20.0);
                assert_close(report.summary.floating_pnl_quote, 10.0);
                assert_close(report.summary.estimated_trading_fee_quote, 0.37);
                assert_eq!(report.points.first().unwrap().totals, NavTotals::default());
                assert_eq!(report.points.last().unwrap().totals, report.summary);
                assert_eq!(report.strategy_points[0].summary, report.summary);
                // Audited daily equity still requires minute valuation.
                assert!(
                    cache
                        .rebuild_priced(request, allocation, store.clone())
                        .await
                        .is_err()
                );
            }
        }
        // Retained queries keep their existing missing-price behavior rather
        // than silently switching valuation because the cache is disabled.
        for days in [1, 7, 29] {
            let error = cache
                .rebuild_available(
                    timeline_request(end - days * day, end, vec!["trade01".into()], vec![]),
                    true,
                    store.clone(),
                )
                .await
                .unwrap_err();
            assert!(
                error
                    .downcast_ref::<minute_marks::PricingUnavailable>()
                    .is_some()
            );
        }
        assert_eq!(store.status().requests, 0);
    }

    fn minute_marks(rows: &[(i64, f64)], revision: u64) -> MinuteMarks {
        MinuteMarks::Loaded {
            revision,
            prices: BTreeMap::from([(
                ("BTCUSDT".into(), 1),
                rows.iter()
                    .map(|(ts, price)| {
                        (
                            ts.div_euclid(crate::kline::MINUTE_US) * crate::kline::MINUTE_US
                                - crate::kline::MINUTE_US,
                            *price,
                        )
                    })
                    .collect(),
            )]),
        }
    }

    #[test]
    fn minute_valuation_removes_stale_start_and_marks_without_a_trade() {
        let m = crate::kline::MINUTE_US;
        let cache = minute_mark_fixture(vec![
            strategy_event_at(1, 1, "BTCUSDT", 1, 1, 100.0, 2.0, "alpha"),
            strategy_event_at(80 * m, 80 * m, "BTCUSDT", 1, 2, 126.0, 0.5, "alpha"),
        ]);
        let request = timeline_request(60 * m, 90 * m, vec!["trade01".into()], vec![]);
        let prices = minute_marks(
            &[
                (60 * m, 120.0),
                (75 * m, 125.0),
                (80 * m, 127.0),
                (90 * m, 130.0),
            ],
            1,
        );
        let raw = cache.rebuild(request.clone(), true).unwrap();
        let marked = cache
            .rebuild_with_prices(request.clone(), true, Some(&prices))
            .unwrap();
        assert_eq!(marked.valuation, minute_marks::VALUATION);
        assert_eq!(marked.points[0].totals, NavTotals::default());
        assert_close(marked.points[1].totals.nav_change_before_fee_quote, 10.0);
        assert_close(raw.points[1].totals.nav_change_before_fee_quote, 0.0);
        assert_close(raw.summary.nav_change_before_fee_quote, 52.0);
        assert_close(marked.summary.nav_change_before_fee_quote, 18.0);
        assert_close(marked.summary.nav_change_after_fee_quote, 17.937);
        assert_eq!(raw.summary.fill_count, marked.summary.fill_count);
        assert_eq!(raw.summary.volume_quote, marked.summary.volume_quote);
        assert_eq!(
            raw.summary.estimated_trading_fee_quote,
            marked.summary.estimated_trading_fee_quote
        );
        assert_eq!(
            raw.summary.realized_pnl_before_fee_quote,
            marked.summary.realized_pnl_before_fee_quote
        );
        assert_eq!(marked.points.last().unwrap().totals, marked.summary);
        assert_eq!(marked.strategy_points[0].summary, marked.summary);
        assert_close(marked.symbols[0].net_position_value_quote, 195.0);
        let exported = rebuild_strategy_pnl_with_prices(
            &cache.config,
            StrategyPnlRequest {
                source_id: "trade01".into(),
                strategy_name: "alpha".into(),
                start_ts_us: 60 * m,
                end_ts_us: 90 * m,
            },
            &cache.snapshots,
            &cache.strategy_snapshots,
            &cache.histories,
            Some(&prices),
        )
        .unwrap();
        assert_eq!(exported.valuation, marked.valuation);
        assert_close(exported.rows[1].totals.nav_change_before_fee_quote, 13.5);
        assert_eq!(exported.rows.last().unwrap().totals, marked.summary);
        assert!(Arc::ptr_eq(
            &marked,
            &cache
                .rebuild_with_prices(request.clone(), true, Some(&prices))
                .unwrap()
        ));
        let revised = minute_marks(&[(60 * m, 120.0), (75 * m, 125.0), (90 * m, 131.0)], 2);
        assert_close(
            cache
                .rebuild_with_prices(request, true, Some(&revised))
                .unwrap()
                .summary
                .nav_change_before_fee_quote,
            19.5,
        );
        assert_close(marked.summary.nav_change_before_fee_quote, 18.0);
    }

    #[test]
    fn minute_valuation_keeps_boundary_executions_and_rebates() {
        let m = crate::kline::MINUTE_US;
        let mut cache = minute_mark_fixture(vec![
            strategy_event_at(1, 1, "BTCUSDT", 1, 1, 100.0, 2.0, "alpha"),
            strategy_event_at(60 * m, 60 * m, "BTCUSDT", 1, 2, 121.0, 1.0, "alpha"),
        ]);
        // Rebuild with negative configured fees to verify rebates retain their sign.
        cache = NavTimelineCache::build(
            app_config(vec![source("trade01", Some(-0.001))]),
            cache.snapshots.clone(),
            cache.strategy_snapshots.clone(),
            cache.histories.clone(),
        )
        .unwrap();
        let prices = minute_marks(&[(60 * m, 120.0), (75 * m, 125.0)], 1);
        let request = timeline_request(60 * m, 75 * m, vec![], vec![]);
        let report = cache
            .rebuild_with_prices(request, true, Some(&prices))
            .unwrap();
        assert_eq!(report.points[0].totals, NavTotals::default());
        assert_close(report.summary.nav_change_before_fee_quote, 6.0);
        assert_close(report.summary.estimated_trading_fee_quote, -0.121);
        assert_close(report.summary.nav_change_after_fee_quote, 6.121);
        let zero = cache
            .rebuild_with_prices(
                timeline_request(60 * m, 60 * m, vec![], vec![]),
                true,
                Some(&prices),
            )
            .unwrap();
        assert_eq!(zero.points.len(), 1);
        assert_eq!(zero.points[0].totals, zero.summary);
        assert_close(zero.summary.nav_change_before_fee_quote, 1.0);
        assert_close(zero.summary.nav_change_after_fee_quote, 1.121);
    }

    #[test]
    fn minute_valuation_requires_all_open_strategy_marks_even_when_account_is_flat() {
        let m = crate::kline::MINUTE_US;
        let strategies = BTreeMap::from([(
            "trade01".into(),
            strategy_position_snapshot(
                "trade01",
                1,
                vec![
                    ("alpha", "BTCUSDT", 2.0, 100.0),
                    ("beta", "BTCUSDT", -2.0, 100.0),
                ],
            ),
        )]);
        let cache = NavTimelineCache::build(
            app_config(vec![source("trade01", Some(0.0))]),
            Arc::new(BTreeMap::new()),
            Arc::new(strategies),
            Arc::new(BTreeMap::from([(
                "trade01".into(),
                NavSourceHistory::default(),
            )])),
        )
        .unwrap();
        let request = timeline_request(60 * m, 75 * m, vec![], vec![]);
        let prices = minute_marks(&[(60 * m, 120.0), (75 * m, 130.0)], 1);
        let report = cache
            .rebuild_with_prices(request.clone(), true, Some(&prices))
            .unwrap();
        assert_close(report.summary.nav_change_before_fee_quote, 0.0);
        assert_close(
            report
                .strategy_points
                .iter()
                .find(|s| s.strategy == "alpha")
                .unwrap()
                .summary
                .nav_change_before_fee_quote,
            20.0,
        );
        assert_close(
            report
                .strategy_points
                .iter()
                .find(|s| s.strategy == "beta")
                .unwrap()
                .summary
                .nav_change_before_fee_quote,
            -20.0,
        );
        let missing = minute_marks(&[(60 * m, 120.0)], 2);
        assert!(
            cache
                .rebuild_with_prices(request.clone(), true, Some(&missing))
                .is_err()
        );
        let repaired = minute_marks(&[(60 * m, 120.0), (75 * m, 130.0)], 2);
        assert!(
            cache
                .rebuild_with_prices(request, true, Some(&repaired))
                .is_ok()
        );
    }

    #[test]
    fn fresh_cross_exchange_portfolio_starts_at_zero_without_snapshots_or_orders() {
        let mut okx = source("okx", Some(0.00015));
        okx.venue = "okex-futures".into();
        let mut config = app_config(vec![okx, source("bn", Some(0.000146))]);
        config.accounts.insert(
            "spread-account".into(),
            crate::managed_accounts::AccountConfig {
                name: "Spread".into(),
                source_ids: vec!["okx".into(), "bn".into()],
                created_at_us: 1_800_000_000_000_000,
            },
        );
        let cache = NavTimelineCache::build(
            config.clone(),
            Arc::new(BTreeMap::new()),
            Arc::new(BTreeMap::new()),
            Arc::new(BTreeMap::from([
                ("okx".into(), NavSourceHistory::default()),
                ("bn".into(), NavSourceHistory::default()),
            ])),
        )
        .unwrap();
        let dashboard = cache.dashboard_report();
        assert_eq!(dashboard.sources.len(), 2);
        for leg in &dashboard.sources {
            assert_eq!(leg.order_event_count, 0);
            assert_eq!(leg.initial_position_count, 0);
            assert_eq!(leg.initial_position_snapshot_ts_us, None);
            assert_eq!(leg.totals, NavTotals::default());
        }
        let public = crate::managed_accounts::project_report(&config, &dashboard);
        assert_eq!(public.source_count, 1);
        assert_eq!(public.sources.len(), 1);
        let account = &public.sources[0];
        assert_eq!(account.source_id, "spread-account");
        assert_eq!(account.initial_position_snapshot_ts_us, None);
        assert_eq!(account.order_event_count, 0);
        assert_eq!(account.totals, NavTotals::default());
        assert_eq!(account.execution_sources.len(), 2);
        assert_eq!(account.maker_fee_rate, None);
        assert!(
            account
                .execution_sources
                .iter()
                .all(|s| s.taker_fee_rate.is_some())
        );
        let report = cache
            .rebuild_with_prices(
                timeline_request(
                    1_800_000_000_000_000,
                    1_800_086_400_000_000,
                    vec!["okx".into(), "bn".into()],
                    vec![],
                ),
                true,
                None,
            )
            .unwrap();
        assert_eq!(report.summary, NavTotals::default());
        assert!(report.symbols.is_empty());
        assert!(report.strategy_points.is_empty());
        assert!(!report.points.is_empty());
        assert!(
            report
                .points
                .iter()
                .all(|p| p.totals == NavTotals::default())
        );
    }

    #[test]
    fn cross_exchange_strategy_totals_keep_fifo_prices_and_fees_independent() {
        let m = crate::kline::MINUTE_US;
        let history = |events: Vec<UniformOrderEvent>| NavSourceHistory {
            events: events.into_iter().map(Arc::<NavEvent>::from).collect(),
            ..Default::default()
        };
        let histories = BTreeMap::from([
            (
                "okx".into(),
                history(vec![
                    strategy_event_at(1, 1, "BTCUSDT", 3, 1, 100.0, 2.0, "spread"),
                    strategy_event_at(65 * m, 65 * m, "BTCUSDT", 3, 2, 150.0, 1.0, "spread"),
                ]),
            ),
            (
                "bn".into(),
                history(vec![
                    strategy_event_at(2, 2, "BTCUSDT", 1, 2, 110.0, 2.0, "spread"),
                    strategy_event_at(70 * m, 70 * m, "BTCUSDT", 1, 1, 145.0, 1.0, "spread"),
                ]),
            ),
        ]);
        let mut okx = source("okx", Some(0.001));
        okx.venue = "okex-futures".into();
        let mut config = app_config(vec![okx, source("bn", Some(0.002))]);
        config.accounts.insert(
            "spread-account".into(),
            crate::managed_accounts::AccountConfig {
                name: "Spread".into(),
                source_ids: vec!["okx".into(), "bn".into()],
                created_at_us: 1,
            },
        );
        let cache = NavTimelineCache::build(
            config.clone(),
            Arc::new(BTreeMap::new()),
            Arc::new(BTreeMap::new()),
            Arc::new(histories),
        )
        .unwrap();
        let mut prices = minute_marks(&[(60 * m, 130.0), (75 * m, 155.0)], 1);
        if let MinuteMarks::Loaded { prices, .. } = &mut prices {
            prices.insert(
                ("BTCUSDT".into(), 3),
                BTreeMap::from([(59 * m, 120.0), (74 * m, 160.0)]),
            );
            // Raw exports also value both legs at every factual fill time.
            for venue in [1, 3] {
                prices
                    .get_mut(&("BTCUSDT".into(), venue))
                    .unwrap()
                    .extend([(64 * m, 140.0), (69 * m, 145.0)]);
            }
        }
        let rebuild = |ids| {
            cache
                .rebuild_with_prices(
                    timeline_request(60 * m, 75 * m, ids, vec![]),
                    true,
                    Some(&prices),
                )
                .unwrap()
        };
        let okx = rebuild(vec!["okx".into()]);
        let bn = rebuild(vec!["bn".into()]);
        let pair = rebuild(vec!["okx".into(), "bn".into()]);
        assert_close(okx.summary.nav_change_before_fee_quote, 70.0);
        assert_close(bn.summary.nav_change_before_fee_quote, -40.0);
        assert_close(pair.summary.realized_pnl_before_fee_quote, 15.0);
        assert_close(pair.summary.floating_pnl_quote, 15.0);
        assert_close(pair.summary.estimated_trading_fee_quote, 0.44);
        assert_close(pair.summary.nav_change_after_fee_quote, 29.56);
        assert_close(
            pair.summary.nav_change_after_fee_quote,
            okx.summary.nav_change_after_fee_quote + bn.summary.nav_change_after_fee_quote,
        );
        assert_eq!(pair.strategy_points.len(), 1);
        assert_eq!(pair.strategy_points[0].strategy, "spread");
        assert_eq!(pair.strategy_points[0].summary, pair.summary);
        assert_close(pair.symbols[0].net_quantity, 0.0);
        assert_eq!(pair.symbols[0].source_count, 2);
        assert_eq!(pair.symbols[0].venue_count, 2);
        let public = crate::managed_accounts::project_report(&config, &cache.dashboard_report());
        assert_eq!(public.source_count, 1);
        assert_eq!(public.sources[0].execution_sources.len(), 2);
        assert_eq!(public.sources[0].symbols[0].venues.len(), 2);
        let exported = rebuild_strategy_pnl_with_prices(
            &config,
            StrategyPnlRequest {
                source_id: "spread-account".into(),
                strategy_name: "spread".into(),
                start_ts_us: 60 * m,
                end_ts_us: 75 * m,
            },
            &BTreeMap::new(),
            &BTreeMap::new(),
            &cache.histories(),
            Some(&prices),
        )
        .unwrap();
        assert_eq!(exported.source_id, "spread-account");
        assert_eq!(exported.rows.last().unwrap().totals, pair.summary);
        assert_eq!(
            exported
                .rows
                .iter()
                .filter_map(|r| r.execution_source_id.as_deref())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["okx", "bn"])
        );
    }

    #[test]
    fn minute_valuation_keeps_sources_cash_perps_and_symbol_selection_isolated() {
        let m = crate::kline::MINUTE_US;
        let history = |events: Vec<UniformOrderEvent>| NavSourceHistory {
            events: events.into_iter().map(Arc::<NavEvent>::from).collect(),
            ..Default::default()
        };
        let histories = BTreeMap::from([
            (
                "a".into(),
                history(vec![
                    strategy_event_at(1, 1, "BTCUSDT", 1, 1, 100.0, 2.0, "alpha"),
                    strategy_event_at(2, 2, "BTC", 0, 1, 20.0, 3.0, "alpha"),
                    strategy_event_at(65 * m, 65 * m, "BTCUSDT", 1, 2, 130.0, 1.0, "alpha"),
                ]),
            ),
            (
                "b".into(),
                history(vec![strategy_event_at(
                    1, 1, "BTCUSDT", 1, 2, 200.0, 1.0, "alpha",
                )]),
            ),
        ]);
        let cache = NavTimelineCache::build(
            app_config(vec![source("a", Some(0.0)), source("b", Some(0.0))]),
            Arc::new(BTreeMap::new()),
            Arc::new(BTreeMap::new()),
            Arc::new(histories),
        )
        .unwrap();
        let mut prices = minute_marks(&[(60 * m, 120.0), (75 * m, 140.0)], 1);
        let selected = cache
            .rebuild_with_prices(
                timeline_request(60 * m, 75 * m, vec![], vec!["BTCUSDT".into()]),
                true,
                Some(&prices),
            )
            .unwrap();
        assert_close(selected.summary.nav_change_before_fee_quote, 10.0);
        assert_eq!(selected.symbols.len(), 1);
        if let MinuteMarks::Loaded { prices, .. } = &mut prices {
            prices.insert(
                ("BTC".into(), 0),
                BTreeMap::from([(59 * m, 30.0), (74 * m, 35.0)]),
            );
        }
        let report = cache
            .rebuild_with_prices(
                timeline_request(60 * m, 75 * m, vec![], vec![]),
                true,
                Some(&prices),
            )
            .unwrap();
        assert_close(report.summary.nav_change_before_fee_quote, 25.0);
        assert_close(report.summary.realized_pnl_before_fee_quote, 30.0);
        let perp = report
            .symbols
            .iter()
            .find(|s| s.symbol == "BTCUSDT")
            .unwrap();
        assert_eq!(perp.source_count, 2);
        assert_close(perp.long_quantity, 1.0);
        assert_close(perp.short_quantity, 1.0);
        assert_close(
            report
                .strategy_points
                .iter()
                .map(|s| s.summary.nav_change_before_fee_quote)
                .sum(),
            25.0,
        );
        let one = cache
            .rebuild_with_prices(
                timeline_request(60 * m, 75 * m, vec!["b".into()], vec![]),
                true,
                Some(&prices),
            )
            .unwrap();
        assert_close(one.summary.nav_change_before_fee_quote, -20.0);
        assert_close(one.summary.realized_pnl_before_fee_quote, 0.0);
    }

    #[test]
    fn minute_valuation_system_close_stays_in_account_residual() {
        let m = crate::kline::MINUTE_US;
        let strategies = BTreeMap::from([(
            "trade01".into(),
            strategy_position_snapshot("trade01", 1, vec![("alpha", "BTCUSDT", 2.0, 100.0)]),
        )]);
        let history = NavSourceHistory {
            events: vec![strategy_event_at(
                65 * m,
                65 * m,
                "BTCUSDT",
                1,
                2,
                125.0,
                1.0,
                "system_position_close",
            )]
            .into_iter()
            .map(Arc::<NavEvent>::from)
            .collect(),
            ..Default::default()
        };
        let cache = NavTimelineCache::build(
            app_config(vec![source("trade01", Some(0.001))]),
            Arc::new(BTreeMap::new()),
            Arc::new(strategies),
            Arc::new(BTreeMap::from([("trade01".into(), history)])),
        )
        .unwrap();
        let prices = minute_marks(&[(60 * m, 120.0), (75 * m, 130.0)], 1);
        let report = cache
            .rebuild_with_prices(
                timeline_request(60 * m, 75 * m, vec![], vec![]),
                true,
                Some(&prices),
            )
            .unwrap();
        assert_close(report.summary.nav_change_before_fee_quote, 15.0);
        let alpha = report
            .strategy_points
            .iter()
            .find(|s| s.strategy == "alpha")
            .unwrap();
        let residual = report
            .strategy_points
            .iter()
            .find(|s| s.strategy == UNALLOCATED_STRATEGY)
            .unwrap();
        assert_close(alpha.summary.nav_change_before_fee_quote, 20.0);
        assert_close(residual.summary.nav_change_before_fee_quote, -5.0);
        assert_close(alpha.summary.estimated_trading_fee_quote, 0.0);
        assert_close(residual.summary.estimated_trading_fee_quote, 0.125);
        assert_close(
            report
                .strategy_points
                .iter()
                .map(|s| s.summary.nav_change_after_fee_quote)
                .sum(),
            report.summary.nav_change_after_fee_quote,
        );
    }

    #[test]
    fn timeline_uses_pre_window_fills_and_resets_the_window_to_zero() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trade01");
        write_events(
            &path,
            &[
                event_at(1, 1, "BTCUSDT", 1, 1, 100.0, 1.0),
                event_at(3, 3, "BTCUSDT", 1, 2, 110.0, 1.0),
            ],
        );
        let report = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &app_config(vec![source_at("trade01", &path, 0.0)]),
            timeline_request(2, 4, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
        )
        .unwrap();

        assert_eq!(report.points.first().unwrap().ts_us, 2);
        assert_close(
            report
                .points
                .first()
                .unwrap()
                .totals
                .nav_change_before_fee_quote,
            0.0,
        );
        assert_close(report.summary.nav_change_before_fee_quote, 10.0);
        assert_close(
            report
                .points
                .last()
                .unwrap()
                .totals
                .nav_change_before_fee_quote,
            10.0,
        );
    }

    #[test]
    fn timeline_clamps_all_windows_to_selected_history_and_keeps_boundary_fills() {
        let day = crate::funding_rates::DAY_US;
        let end = 100 * day;
        let first = end - day / 2 + 123; // Preserve microseconds, including the first fill.
        let config = app_config(vec![
            source("trade01", Some(0.001)),
            source("trade02", Some(0.001)),
        ]);
        let histories = Arc::new(NavSourceHistories::from([
            (
                "trade01".into(),
                NavSourceHistory::from_test_events(im::vector![
                    Arc::from(strategy_event_at(
                        first, first, "BTCUSDT", 1, 1, 100.0, 1.0, "alpha"
                    )),
                    Arc::from(strategy_event_at(
                        end, end, "BTCUSDT", 1, 2, 110.0, 1.0, "alpha"
                    )),
                ]),
            ),
            (
                "trade02".into(),
                NavSourceHistory::from_test_events(im::vector![Arc::from(event_at(
                    1, 1, "BTCUSDT", 1, 1, 1000.0, 100.0
                )),]),
            ),
        ]));
        let cache = NavTimelineCache::build(
            config.clone(),
            Arc::default(),
            Arc::default(),
            histories.clone(),
        )
        .unwrap();
        for days in [Some(1), Some(7), Some(30), Some(60), Some(90), None] {
            let request = NavTimelineRequest {
                start_ts_us: days.map(|days| end - days * day),
                ..timeline_request(first, end, vec!["trade01".into()], vec![])
            };
            let uncached = rebuild_nav_timeline_from_histories_with_snapshots(
                &config,
                request.clone(),
                &BTreeMap::new(),
                &histories,
            )
            .unwrap();
            for allocation in [false, true] {
                let report = cache.rebuild(request.clone(), allocation).unwrap();
                assert_eq!(report.as_ref(), &uncached);
                assert_eq!(report.start_ts_us, first);
                assert_eq!(report.earliest_start_ts_us, first);
                assert_eq!(report.end_ts_us, end);
                assert_eq!(report.summary.fill_count, 2);
                assert_close(report.summary.realized_pnl_before_fee_quote, 10.0);
                assert_close(report.summary.estimated_trading_fee_quote, 0.21);
                assert_eq!(report.points.first().unwrap().totals, NavTotals::default());
                assert_eq!(report.points.last().unwrap().totals, report.summary);
                assert_eq!(report.strategy_points[0].summary, report.summary);
            }
        }
    }

    #[test]
    fn timeline_clamp_respects_snapshot_anchors_empty_history_and_invalid_ranges() {
        let config = app_config(vec![source("trade01", Some(0.0))]);
        let histories = Arc::new(NavSourceHistories::from([(
            "trade01".into(),
            NavSourceHistory::default(),
        )]));
        let snapshots = Arc::new(SourcePositionSnapshots::from([(
            "trade01".into(),
            position_snapshot("trade01", 10, 1.0, Some(100.0)),
        )]));
        let cache =
            NavTimelineCache::build(config.clone(), snapshots, Arc::default(), histories.clone())
                .unwrap();
        let request = timeline_request(1, 20, vec!["trade01".into()], vec![]);
        for allocation in [false, true] {
            let report = cache.rebuild(request.clone(), allocation).unwrap();
            assert_eq!(report.start_ts_us, 10);
            assert_eq!(report.earliest_start_ts_us, 10);
            assert_eq!(report.summary, NavTotals::default());
            assert_eq!(report.symbols[0].net_quantity, 1.0);
        }
        let empty =
            NavTimelineCache::build(config, Arc::default(), Arc::default(), histories).unwrap();
        assert_eq!(
            empty.rebuild(request.clone(), false).unwrap().start_ts_us,
            1
        );
        assert_eq!(
            empty
                .rebuild(
                    NavTimelineRequest {
                        start_ts_us: None,
                        ..request
                    },
                    false
                )
                .unwrap()
                .start_ts_us,
            20
        );
        assert!(
            cache
                .rebuild(timeline_request(21, 20, vec![], vec![]), false)
                .unwrap_err()
                .to_string()
                .contains("end timestamp")
        );
    }

    #[test]
    fn timeline_counts_a_fill_exactly_at_the_window_start() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trade01");
        write_events(
            &path,
            &[
                event_at(1, 1, "BTCUSDT", 1, 1, 100.0, 1.0),
                event_at(2, 2, "BTCUSDT", 1, 2, 110.0, 1.0),
            ],
        );
        let report = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &app_config(vec![source_at("trade01", &path, 0.0)]),
            timeline_request(2, 3, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
        )
        .unwrap();

        assert_eq!(report.summary.fill_count, 1);
        assert_close(report.summary.realized_pnl_before_fee_quote, 10.0);
    }

    #[test]
    fn strategy_pnl_returns_raw_strategy_fills_and_an_exact_terminal_mark() {
        let strategy_a = "cta_a";
        let strategy_b = "cta_b";
        let config = app_config(vec![source("trade01", Some(0.0))]);
        let histories = NavSourceHistories::from([(
            "trade01".to_string(),
            NavSourceHistory {
                events: vec![
                    strategy_event_at(1, 1, "BTCUSDT", 1, 1, 100.0, 1.0, strategy_a),
                    strategy_event_at(2, 2, "BTCUSDT", 1, 1, 105.0, 1.0, strategy_b),
                    strategy_event_at(3, 3, "BTCUSDT", 1, 1, 100.0, 1.0, strategy_a),
                    strategy_event_at(4, 4, "BTCUSDT", 1, 1, 120.0, 1.0, strategy_b),
                ]
                .into_iter()
                .map(Arc::<NavEvent>::from)
                .collect(),
                liquidity_by_order: LiquidityByOrder::new(),
                ..Default::default()
            },
        )]);

        let report = rebuild_strategy_pnl_from_histories_with_snapshots(
            &config,
            StrategyPnlRequest {
                source_id: "trade01".to_string(),
                strategy_name: strategy_a.to_string(),
                start_ts_us: 2,
                end_ts_us: 4,
            },
            &SourcePositionSnapshots::new(),
            &histories,
        )
        .unwrap();

        assert_eq!(report.rows.len(), 3);
        assert_eq!(report.rows[0].row_kind, StrategyPnlRowKind::WindowStart);
        assert_eq!(report.rows[1].row_kind, StrategyPnlRowKind::Fill);
        assert_eq!(report.rows[1].ts_us, 3);
        assert_eq!(report.rows[2].row_kind, StrategyPnlRowKind::WindowEnd);
        assert_eq!(report.rows[2].ts_us, 4);
        assert_close(report.rows[1].totals.nav_change_before_fee_quote, 0.0);
        assert_close(report.rows[2].totals.floating_pnl_quote, 40.0);
        assert_close(report.rows[2].totals.nav_change_after_fee_quote, 40.0);
    }

    #[test]
    fn cached_strategy_pnl_uses_catalog_fees_and_the_new_empty_account_anchor() {
        let source_id = "bybit_exec_trade01";
        let strategy = "lgq_cta_symbol_mean";
        let mut source = source(source_id, None);
        source.venue = "bybit-futures".into();
        assert!(source.nav_fee_rates().is_err());
        let config = app_config(vec![source]);
        let snapshots = Arc::new(SourcePositionSnapshots::from([(
            source_id.into(),
            PositionSnapshot {
                source_id: source_id.into(),
                snapshot_ts_us: 10,
                positions: vec![],
            },
        )]));
        let strategies = Arc::new(SourceStrategyPositionSnapshots::from([(
            source_id.into(),
            StrategyPositionSnapshot {
                opening_restatement: None,
                source_id: source_id.into(),
                snapshot_ts_us: 5,
                positions: vec![StrategySnapshotPosition {
                    strategy_name: strategy.into(),
                    symbol: "BTCUSDT".into(),
                    venue_code: 5,
                    quantity: 9.0,
                    reference_price: 100.0,
                }],
            },
        )]));
        let histories = Arc::new(NavSourceHistories::from([(
            source_id.into(),
            NavSourceHistory {
                events: vec![
                    strategy_event_at(9, 9, "BTCUSDT", 5, 1, 1.0, 100.0, strategy),
                    strategy_event_at(20, 20, "BTCUSDT", 5, 1, 100.0, 1.0, strategy),
                    strategy_event_at(30, 30, "BTCUSDT", 5, 2, 110.0, 1.0, strategy),
                ]
                .into_iter()
                .map(|mut event| {
                    event.fill_liquidity = Some(crate::model::FillLiquidity::Taker);
                    Arc::<NavEvent>::from(event)
                })
                .collect(),
                ..Default::default()
            },
        )]));
        let fees = |rate| {
            BTreeMap::from([(
                source_id.into(),
                FeeRates {
                    maker: -0.0001,
                    taker: rate,
                    by_quote: Default::default(),
                },
            )])
        };
        let cache = NavTimelineCache::build(
            config.clone().with_fee_rates(&fees(0.001)),
            snapshots.clone(),
            strategies.clone(),
            histories.clone(),
        )
        .unwrap();
        let request = StrategyPnlRequest {
            source_id: source_id.into(),
            strategy_name: strategy.into(),
            start_ts_us: 10,
            end_ts_us: 30,
        };
        let report = cache.rebuild_strategy_pnl(request.clone()).unwrap();
        assert_eq!(report.rows[0].totals, NavTotals::default());
        let terminal = report.rows.last().unwrap().totals;
        assert_eq!(terminal.fill_count, 2);
        assert_eq!(terminal.taker_fill_count, 2);
        assert_close(terminal.realized_pnl_before_fee_quote, 10.0);
        assert_close(terminal.estimated_trading_fee_quote, 0.21);
        assert_close(terminal.nav_change_after_fee_quote, 9.79);
        let timeline = cache
            .rebuild(
                timeline_request(10, 30, vec![source_id.into()], vec![]),
                true,
            )
            .unwrap();
        assert_eq!(terminal, timeline.summary);
        let dashboard = cache.dashboard_report();
        assert_eq!(dashboard.sources[0].initial_position_count, 0);
        assert_eq!(
            dashboard.sources[0].initial_position_snapshot_ts_us,
            Some(10)
        );

        let updated = NavTimelineCache::refresh(
            config.with_fee_rates(&fees(0.002)),
            snapshots,
            strategies,
            histories,
            Some(&cache),
        )
        .unwrap();
        let refreshed = updated.rebuild_strategy_pnl(request.clone()).unwrap();
        assert_close(
            refreshed
                .rows
                .last()
                .unwrap()
                .totals
                .nav_change_after_fee_quote,
            9.58,
        );
        assert_eq!(cache.rebuild_strategy_pnl(request).unwrap(), report);
    }

    #[test]
    fn timeline_fee_after_nav_differs_by_the_estimated_window_fees() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trade01");
        write_events(
            &path,
            &[
                event_at(1, 1, "BTCUSDT", 1, 1, 100.0, 1.0),
                event_at(2, 2, "BTCUSDT", 1, 2, 110.0, 1.0),
            ],
        );
        let report = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &app_config(vec![source_at("trade01", &path, 0.001)]),
            timeline_request(1, 2, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
        )
        .unwrap();

        assert_close(report.summary.nav_change_before_fee_quote, 10.0);
        assert_close(report.summary.estimated_trading_fee_quote, 0.21);
        assert_close(report.summary.nav_change_after_fee_quote, 9.79);
    }

    #[test]
    fn persisted_mixed_strategy_fills_keep_two_fifos_and_one_strategy_total() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("mixed");
        write_events(
            &path,
            &[
                strategy_event_at(1, 1, "BTCUSDT", 0, 1, 100.0, 1.0, "basis"),
                strategy_event_at(2, 2, "BTCUSDT", 1, 2, 120.0, 1.0, "basis"),
                strategy_event_at(3, 3, "BTCUSDT", 0, 2, 110.0, 1.0, "basis"),
                strategy_event_at(4, 4, "BTCUSDT", 1, 1, 115.0, 1.0, "basis"),
            ],
        );
        let config = app_config(vec![source_at("mixed", &path, 0.0)]);
        let before_close = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &config,
            timeline_request(1, 2, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
        )
        .unwrap();
        assert_close(before_close.summary.realized_pnl_before_fee_quote, 0.0);
        let complete = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &config,
            timeline_request(1, 4, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
        )
        .unwrap();
        assert_eq!(complete.available_symbols, vec!["BTC", "BTCUSDT"]);
        assert_eq!(complete.available_strategies, vec!["basis"]);
        assert_close(
            complete.strategy_points[0]
                .summary
                .realized_pnl_before_fee_quote,
            15.0,
        );
        assert_close(complete.summary.realized_pnl_before_fee_quote, 15.0);
    }

    #[test]
    fn paced_partial_fills_keep_one_account_fact_and_independent_fifo_fees() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trade01");
        let shared = |ts, price, qty, a, b, role| {
            let mut e = event(ts, "BTCUSDT", 1, 1, price, qty);
            e.client_order_id = 77;
            e.amount_initial = 0.30;
            e.from_key_text =
                format!(r#"paced_exec:[["batch_exec:a",123,20,{a}],["batch_exec:b",125,10,{b}]]"#);
            e.from_key = e.from_key_text.as_bytes().to_vec();
            e.fill_liquidity = Some(role);
            e
        };
        write_events(
            &path,
            &[
                shared(1, 100., 0.12, 8, 4, crate::model::FillLiquidity::Maker),
                shared(2, 110., 0.09, 6, 3, crate::model::FillLiquidity::Taker),
                strategy_event_at(3, 3, "BTCUSDT", 1, 2, 120., 0.14, "a"),
            ],
        );
        let mut source = source_at("trade01", &path, 0.001);
        source.maker_fee_rate = Some(-0.0001);
        source.taker_fee_rate = Some(0.0003);
        source.estimated_fee_rate = None;
        let report = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &app_config(vec![source]),
            timeline_request(1, 3, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
        )
        .unwrap();
        assert_eq!(report.available_strategies, ["a", "b"]);
        assert_eq!(report.summary.fill_count, 3);
        let summary = |name| {
            report
                .strategy_points
                .iter()
                .find(|p| p.strategy == name)
                .unwrap()
                .summary
        };
        let a = summary("a");
        let b = summary("b");
        assert_eq!((a.fill_count, b.fill_count), (3, 2));
        assert_close(a.realized_pnl_before_fee_quote, 2.2);
        assert_close(b.floating_pnl_quote, 1.1);
        assert_close(b.estimated_trading_fee_quote, 4. * -0.0001 + 3.3 * 0.0003);
        assert_close(
            a.estimated_trading_fee_quote + b.estimated_trading_fee_quote,
            report.summary.estimated_trading_fee_quote,
        );
        assert_close(
            a.nav_change_after_fee_quote + b.nav_change_after_fee_quote,
            report.summary.nav_change_after_fee_quote,
        );
    }

    #[test]
    fn timeline_splits_one_source_nav_by_batch_exec_strategy() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trade01");
        let strategy_a = "CTA_SK_C40V6PosT1_LXY_filter_Position";
        let strategy_b = "CTA_SK_C40V6PosV5_V2_LXY_filter_Position";
        write_events(
            &path,
            &[
                strategy_event_at(1, 1, "BTCUSDT", 1, 1, 100.0, 1.0, strategy_a),
                strategy_event_at(2, 2, "BTCUSDT", 1, 2, 110.0, 1.0, strategy_b),
                strategy_event_at(3, 3, "BTCUSDT", 1, 2, 120.0, 1.0, strategy_a),
            ],
        );

        let report = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &app_config(vec![source_at("trade01", &path, 0.0)]),
            timeline_request(1, 3, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
        )
        .unwrap();

        assert_eq!(
            report.available_strategies,
            vec![strategy_a.to_string(), strategy_b.to_string()]
        );
        let strategy_a_nav = report
            .strategy_points
            .iter()
            .find(|strategy| strategy.strategy == strategy_a)
            .unwrap()
            .summary
            .nav_change_before_fee_quote;
        let strategy_b_nav = report
            .strategy_points
            .iter()
            .find(|strategy| strategy.strategy == strategy_b)
            .unwrap()
            .summary
            .nav_change_before_fee_quote;
        assert_close(strategy_a_nav, 20.0);
        assert_close(strategy_b_nav, -10.0);
        assert_close(
            strategy_a_nav + strategy_b_nav,
            report.summary.nav_change_before_fee_quote,
        );
    }

    #[test]
    fn cta_summary_excludes_reserve_hedge_and_system_close_fills() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trade01");
        write_events(
            &path,
            &[
                strategy_event_at(1, 1, "BTCUSDT", 1, 1, 100.0, 1.0, "cta_a"),
                strategy_event_at(2, 1, "BNBUSDC", 1, 2, 600.0, 1.0, "SYSTEM_BNB_RESERVE"),
                strategy_event_at(3, 1, "ETHUSDT", 1, 1, 10.0, 1.0, "SYSTEM_POSITION_CLOSE"),
                strategy_event_at(4, 3, "BTCUSDT", 1, 2, 120.0, 1.0, "cta_a"),
                strategy_event_at(5, 3, "BNBUSDC", 1, 1, 650.0, 1.0, "SYSTEM_BNB_RESERVE"),
                strategy_event_at(6, 3, "ETHUSDT", 1, 2, 12.0, 1.0, "SYSTEM_POSITION_CLOSE"),
            ],
        );

        let report = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &app_config(vec![source_at("trade01", &path, 0.0)]),
            timeline_request(1, 3, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
        )
        .unwrap();

        assert!(!report.has_unallocated_opening_inventory());
        assert_close(
            report.summary.nav_change_before_fee_quote,
            20.0 - 50.0 + 2.0,
        );
        assert_close(report.cta_summary.nav_change_before_fee_quote, 20.0);
        assert_close(report.cta_summary.volume_quote, 220.0);
        assert!(is_cta_strategy("cta_a"));
        for reserved in [
            "SYSTEM_BNB_RESERVE",
            "SYSTEM_POSITION_CLOSE",
            "system_position_close",
            INITIAL_POSITION_STRATEGY,
            UNALLOCATED_STRATEGY,
            UNATTRIBUTED_STRATEGY,
        ] {
            assert!(!is_cta_strategy(reserved), "{reserved}");
        }
    }

    #[test]
    fn strategy_allocation_anchor_replaces_the_legacy_account_anchor() {
        let strategy = "cta_a";
        let config = app_config(vec![source("trade01", Some(0.0))]);
        let histories = NavSourceHistories::from([(
            "trade01".to_string(),
            NavSourceHistory {
                events: vec![
                    strategy_event_at(1, 1, "BTCUSDT", 1, 1, 100.0, 1.0, strategy),
                    strategy_event_at(20, 20, "BTCUSDT", 1, 2, 120.0, 1.0, "system_position_close"),
                ]
                .into_iter()
                .map(Arc::<NavEvent>::from)
                .collect(),
                liquidity_by_order: LiquidityByOrder::new(),
                ..Default::default()
            },
        )]);
        let snapshots = SourcePositionSnapshots::from([(
            "trade01".to_string(),
            position_snapshot("trade01", 1, 1.0, Some(90.0)),
        )]);
        let strategy_snapshots = SourceStrategyPositionSnapshots::from([(
            "trade01".to_string(),
            strategy_position_snapshot("trade01", 10, vec![(strategy, "BTCUSDT", 1.0, 110.0)]),
        )]);

        let report = rebuild_nav_timeline_from_histories_with_strategy_snapshots(
            &config,
            timeline_request(10, 20, Vec::new(), Vec::new()),
            &snapshots,
            &strategy_snapshots,
            &histories,
        )
        .unwrap();

        assert_eq!(report.earliest_start_ts_us, 10);
        assert_eq!(report.summary.fill_count, 1);
        assert_close(report.summary.realized_pnl_before_fee_quote, 10.0);
        assert_close(report.summary.nav_change_before_fee_quote, 10.0);
        assert!(
            !report.available_strategies.iter().any(|name| {
                name == INITIAL_POSITION_STRATEGY || is_system_position_close(name)
            })
        );
        let strategy_report = report
            .strategy_points
            .iter()
            .find(|point| point.strategy == strategy)
            .unwrap();
        assert_close(strategy_report.summary.realized_pnl_before_fee_quote, 0.0);
        assert_close(strategy_report.summary.floating_pnl_quote, 10.0);
        assert_close(strategy_report.gross_position_value_quote, 120.0);
        let unallocated_report = report
            .strategy_points
            .iter()
            .find(|point| point.strategy == UNALLOCATED_STRATEGY)
            .unwrap();
        assert_close(
            unallocated_report.summary.realized_pnl_before_fee_quote,
            10.0,
        );
        assert_close(unallocated_report.summary.floating_pnl_quote, -10.0);
        assert_close(unallocated_report.summary.nav_change_before_fee_quote, 0.0);
        assert_close(unallocated_report.net_position_value_quote, -120.0);
        assert_close(
            report
                .strategy_points
                .iter()
                .map(|point| point.summary.nav_change_before_fee_quote)
                .sum(),
            report.summary.nav_change_before_fee_quote,
        );

        let account_report = rebuild_nav_timeline_from_histories_with_snapshots(
            &config,
            timeline_request(1, 20, Vec::new(), Vec::new()),
            &snapshots,
            &histories,
        )
        .unwrap();
        assert_eq!(account_report.earliest_start_ts_us, 1);
        assert_close(account_report.summary.nav_change_before_fee_quote, 30.0);
        assert!(
            account_report
                .available_strategies
                .iter()
                .any(|name| name == INITIAL_POSITION_STRATEGY)
        );
    }

    #[test]
    fn allocation_mode_reports_system_close_as_unallocated_residual() {
        let strategy = "cta_a";
        let config = app_config(vec![source("trade01", Some(0.0))]);
        let histories = NavSourceHistories::from([(
            "trade01".to_string(),
            NavSourceHistory {
                events: vec![strategy_event_at(
                    20,
                    20,
                    "BTCUSDT",
                    1,
                    2,
                    110.0,
                    1.0,
                    "system_position_close",
                )]
                .into_iter()
                .map(Arc::<NavEvent>::from)
                .collect(),
                liquidity_by_order: LiquidityByOrder::new(),
                ..Default::default()
            },
        )]);
        let strategy_snapshots = SourceStrategyPositionSnapshots::from([(
            "trade01".to_string(),
            strategy_position_snapshot("trade01", 10, vec![(strategy, "BTCUSDT", 0.5, 100.0)]),
        )]);

        let report = rebuild_nav_timeline_from_histories_with_strategy_snapshots(
            &config,
            timeline_request(10, 20, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
            &strategy_snapshots,
            &histories,
        )
        .unwrap();

        assert_close(report.summary.realized_pnl_before_fee_quote, 5.0);
        assert!(
            report
                .available_strategies
                .iter()
                .any(|name| name == UNALLOCATED_STRATEGY)
        );
        let unallocated = report
            .strategy_points
            .iter()
            .find(|point| point.strategy == UNALLOCATED_STRATEGY)
            .unwrap();
        assert_close(unallocated.net_position_value_quote, -110.0);
        assert_close(unallocated.summary.realized_pnl_before_fee_quote, 5.0);
        assert_close(unallocated.summary.floating_pnl_quote, -5.0);
        assert_close(unallocated.summary.nav_change_before_fee_quote, 0.0);
        let strategy_report = report
            .strategy_points
            .iter()
            .find(|point| point.strategy == strategy)
            .unwrap();
        assert_close(strategy_report.summary.realized_pnl_before_fee_quote, 0.0);
        assert_close(strategy_report.summary.floating_pnl_quote, 5.0);
        assert_close(
            report
                .strategy_points
                .iter()
                .map(|point| point.summary.nav_change_before_fee_quote)
                .sum(),
            report.summary.nav_change_before_fee_quote,
        );
    }

    #[test]
    fn allocation_mode_system_close_does_not_consume_named_strategy_lots() {
        let strategy = "rbf";
        let config = app_config(vec![source("trade01", Some(0.0))]);
        let histories = NavSourceHistories::from([(
            "trade01".to_string(),
            NavSourceHistory {
                events: vec![strategy_event_at(
                    20,
                    20,
                    "IOSTUSDT",
                    1,
                    1,
                    1.1,
                    50.0,
                    "system_position_close",
                )]
                .into_iter()
                .map(Arc::<NavEvent>::from)
                .collect(),
                liquidity_by_order: LiquidityByOrder::new(),
                ..Default::default()
            },
        )]);
        let strategy_snapshots = SourceStrategyPositionSnapshots::from([(
            "trade01".to_string(),
            strategy_position_snapshot("trade01", 10, vec![(strategy, "IOSTUSDT", -100.0, 1.0)]),
        )]);

        let report = rebuild_nav_timeline_from_histories_with_strategy_snapshots(
            &config,
            timeline_request(10, 20, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
            &strategy_snapshots,
            &histories,
        )
        .unwrap();

        assert_close(report.summary.realized_pnl_before_fee_quote, -5.0);
        let strategy_report = report
            .strategy_points
            .iter()
            .find(|point| point.strategy == strategy)
            .unwrap();
        assert_close(strategy_report.summary.realized_pnl_before_fee_quote, 0.0);
        assert_close(strategy_report.summary.floating_pnl_quote, -10.0);
        assert_close(strategy_report.net_position_value_quote, -110.0);
        let unallocated = report
            .strategy_points
            .iter()
            .find(|point| point.strategy == UNALLOCATED_STRATEGY)
            .unwrap();
        assert_close(unallocated.net_position_value_quote, 55.0);
        assert_close(unallocated.summary.realized_pnl_before_fee_quote, -5.0);
        assert_close(unallocated.summary.floating_pnl_quote, 5.0);
        assert_close(unallocated.summary.nav_change_before_fee_quote, 0.0);
        assert_close(
            report
                .strategy_points
                .iter()
                .map(|point| point.summary.nav_change_before_fee_quote)
                .sum(),
            report.summary.nav_change_before_fee_quote,
        );
    }

    #[test]
    fn allocation_mode_unallocated_anchor_tracks_the_residual() {
        let strategy = "rbf";
        let config = app_config(vec![source("trade01", Some(0.0))]);
        let histories = NavSourceHistories::from([(
            "trade01".to_string(),
            NavSourceHistory {
                events: vec![strategy_event_at(
                    20,
                    20,
                    "BTCUSDT",
                    1,
                    1,
                    110.0,
                    8.0,
                    "system_position_close",
                )]
                .into_iter()
                .map(Arc::<NavEvent>::from)
                .collect(),
                liquidity_by_order: LiquidityByOrder::new(),
                ..Default::default()
            },
        )]);
        let strategy_snapshots = SourceStrategyPositionSnapshots::from([(
            "trade01".to_string(),
            strategy_position_snapshot(
                "trade01",
                10,
                vec![
                    (UNALLOCATED_STRATEGY, "BTCUSDT", -10.0, 100.0),
                    (strategy, "BTCUSDT", -5.0, 100.0),
                ],
            ),
        )]);

        let report = rebuild_nav_timeline_from_histories_with_strategy_snapshots(
            &config,
            timeline_request(10, 20, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
            &strategy_snapshots,
            &histories,
        )
        .unwrap();

        let strategy_report = report
            .strategy_points
            .iter()
            .find(|point| point.strategy == strategy)
            .unwrap();
        assert_close(strategy_report.summary.realized_pnl_before_fee_quote, 0.0);
        assert_close(strategy_report.summary.floating_pnl_quote, -50.0);
        assert_close(strategy_report.net_position_value_quote, -550.0);
        let unallocated = report
            .strategy_points
            .iter()
            .find(|point| point.strategy == UNALLOCATED_STRATEGY)
            .unwrap();
        assert_close(unallocated.net_position_value_quote, -220.0);
        assert_close(unallocated.summary.realized_pnl_before_fee_quote, -80.0);
        assert_close(unallocated.summary.floating_pnl_quote, -20.0);
        assert_close(unallocated.summary.nav_change_before_fee_quote, -100.0);
        assert_close(
            report
                .strategy_points
                .iter()
                .map(|point| point.summary.nav_change_before_fee_quote)
                .sum(),
            report.summary.nav_change_before_fee_quote,
        );
    }

    #[test]
    fn unallocated_strategy_pnl_lists_system_close_fills() {
        let config = app_config(vec![source("trade01", Some(0.0))]);
        let histories = NavSourceHistories::from([(
            "trade01".to_string(),
            NavSourceHistory {
                events: vec![
                    strategy_event_at(15, 15, "BTCUSDT", 1, 1, 110.0, 8.0, "system_position_close"),
                    strategy_event_at(16, 16, "BTCUSDT", 1, 1, 105.0, 5.0, "cta_a"),
                ]
                .into_iter()
                .map(Arc::<NavEvent>::from)
                .collect(),
                liquidity_by_order: LiquidityByOrder::new(),
                ..Default::default()
            },
        )]);
        let strategy_snapshots = SourceStrategyPositionSnapshots::from([(
            "trade01".to_string(),
            strategy_position_snapshot(
                "trade01",
                10,
                vec![(UNALLOCATED_STRATEGY, "BTCUSDT", -10.0, 100.0)],
            ),
        )]);

        let report = rebuild_strategy_pnl_from_histories_with_strategy_snapshots(
            &config,
            StrategyPnlRequest {
                source_id: "trade01".to_string(),
                strategy_name: UNALLOCATED_STRATEGY.to_string(),
                start_ts_us: 10,
                end_ts_us: 20,
            },
            &SourcePositionSnapshots::new(),
            &strategy_snapshots,
            &histories,
        )
        .unwrap();

        assert_eq!(report.rows.len(), 3);
        assert_eq!(report.rows[0].row_kind, StrategyPnlRowKind::WindowStart);
        assert_eq!(report.rows[1].row_kind, StrategyPnlRowKind::Fill);
        assert_eq!(report.rows[1].ts_us, 15);
        assert_eq!(report.rows[2].row_kind, StrategyPnlRowKind::WindowEnd);
        assert_close(report.rows[1].totals.realized_pnl_before_fee_quote, -80.0);
        assert_close(report.rows[1].totals.floating_pnl_quote, -20.0);
        assert_close(report.rows[2].totals.realized_pnl_before_fee_quote, -90.0);
        assert_close(report.rows[2].totals.nav_change_before_fee_quote, -90.0);
    }

    #[test]
    fn timeline_system_close_realizes_initial_position_without_offsetting_inventory() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trade01");
        write_events(
            &path,
            &[strategy_event_at(
                1,
                200,
                "BTCUSDT",
                1,
                2,
                110.0,
                1.0,
                "system_position_close",
            )],
        );
        let mut snapshots = SourcePositionSnapshots::new();
        snapshots.insert(
            "trade01".to_string(),
            position_snapshot("trade01", 100, 1.0, Some(100.0)),
        );

        let report = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &app_config(vec![source_at("trade01", &path, 0.0)]),
            timeline_request(100, 200, Vec::new(), Vec::new()),
            &snapshots,
        )
        .unwrap();

        assert_eq!(
            report.available_strategies,
            vec![INITIAL_POSITION_STRATEGY.to_string()]
        );
        assert_eq!(report.strategy_points[0].symbol_count, 0);
        assert_close(report.strategy_points[0].gross_position_value_quote, 0.0);
        assert_close(
            report.strategy_points[0]
                .summary
                .realized_pnl_before_fee_quote,
            10.0,
        );
        let attributed_nav = report
            .strategy_points
            .iter()
            .map(|strategy| strategy.summary.nav_change_before_fee_quote)
            .sum::<f64>();
        assert_close(attributed_nav, report.summary.nav_change_before_fee_quote);
        assert_close(report.summary.nav_change_before_fee_quote, 10.0);
    }

    #[test]
    fn strategy_from_key_accepts_stable_exec_family_names() {
        assert_eq!(
            strategy_from_from_key("batch_exec:CTA_SK_C40V6PosT1_LXY_filter_Position"),
            "CTA_SK_C40V6PosT1_LXY_filter_Position"
        );
        assert_eq!(strategy_from_from_key("chase_exec:alpha"), "alpha");
        assert_eq!(
            strategy_from_from_key("batch_exec:system_position_close"),
            "system_position_close"
        );
        assert_eq!(strategy_from_from_key("other:alpha"), UNATTRIBUTED_STRATEGY);
        assert_eq!(strategy_from_from_key("batch_exec:"), UNATTRIBUTED_STRATEGY);
    }

    #[test]
    fn initial_system_close_partial_fills_exports_and_funding_share_ownership() {
        let m = crate::kline::MINUTE_US;
        for initial_qty in [1.0, -1.0] {
            let close_side = if initial_qty > 0.0 { 2 } else { 1 };
            let mut config = app_config(vec![source("trade01", Some(0.001))]);
            config.sources[0].venue = "binance-futures".into();
            let snapshots = Arc::new(BTreeMap::from([(
                "trade01".into(),
                position_snapshot("trade01", 1, initial_qty, Some(100.0)),
            )]));
            let strategies = Arc::new(BTreeMap::new());
            let histories = Arc::new(BTreeMap::from([(
                "trade01".into(),
                NavSourceHistory {
                    events: vec![
                        strategy_event_at(
                            65 * m,
                            65 * m,
                            "BTCUSDT",
                            1,
                            close_side,
                            110.0,
                            0.4,
                            "SYSTEM_POSITION_CLOSE",
                        ),
                        strategy_event_at(
                            70 * m,
                            70 * m,
                            "BTCUSDT",
                            1,
                            close_side,
                            115.0,
                            0.6,
                            "system_position_close",
                        ),
                        strategy_event_at(80 * m, 80 * m, "BTCUSDT", 1, 1, 130.0, 2.0, "alpha"),
                    ]
                    .into_iter()
                    .map(Arc::<NavEvent>::from)
                    .collect(),
                    ..Default::default()
                },
            )]));
            let cache = NavTimelineCache::build(
                config.clone(),
                snapshots.clone(),
                strategies.clone(),
                histories.clone(),
            )
            .unwrap();
            let prices = minute_marks(
                &[
                    (60 * m, 105.0),
                    (65 * m, 110.0),
                    (70 * m, 115.0),
                    (75 * m, 140.0),
                    (80 * m, 130.0),
                    (90 * m, 150.0),
                ],
                1,
            );
            let report = cache
                .rebuild_with_prices(
                    timeline_request(60 * m, 90 * m, vec![], vec![]),
                    true,
                    Some(&prices),
                )
                .unwrap();
            let initial = report
                .strategy_points
                .iter()
                .find(|s| s.strategy == INITIAL_POSITION_STRATEGY)
                .unwrap();
            assert_close(
                initial.summary.nav_change_before_fee_quote,
                initial_qty * 8.0,
            );
            assert_close(initial.summary.estimated_trading_fee_quote, 0.113);
            assert_eq!(initial.summary.fill_count, 2);
            assert_eq!(initial.symbol_count, 0);
            assert_close(initial.gross_position_value_quote, 0.0);
            assert!(
                !report
                    .available_strategies
                    .iter()
                    .any(|s| is_system_position_close(s))
            );
            assert_close(
                report.summary.nav_change_before_fee_quote,
                40.0 + initial_qty * 8.0,
            );
            assert_close(
                report
                    .strategy_points
                    .iter()
                    .map(|s| s.summary.nav_change_after_fee_quote)
                    .sum(),
                report.summary.nav_change_after_fee_quote,
            );

            let export = rebuild_strategy_pnl_with_prices(
                &config,
                StrategyPnlRequest {
                    source_id: "trade01".into(),
                    strategy_name: INITIAL_POSITION_STRATEGY.into(),
                    start_ts_us: 60 * m,
                    end_ts_us: 90 * m,
                },
                &snapshots,
                &strategies,
                &histories,
                Some(&prices),
            )
            .unwrap();
            assert_eq!(
                export
                    .rows
                    .iter()
                    .filter(|r| r.row_kind == StrategyPnlRowKind::Fill)
                    .count(),
                2
            );
            assert_eq!(export.rows.last().unwrap().totals, initial.summary);

            // Once closed, a later price jump cannot create phantom exposure or PnL.
            let later = cache
                .rebuild_with_prices(
                    timeline_request(75 * m, 90 * m, vec![], vec![]),
                    true,
                    Some(&prices),
                )
                .unwrap();
            assert_eq!(later.available_strategies, vec!["alpha"]);
            assert_close(later.summary.nav_change_before_fee_quote, 40.0);
            let rates = BTreeMap::from([(
                "BTCUSDT".into(),
                Arc::new(vec![crate::funding_rates::FundingRate {
                    venue_code: 1,
                    symbol: "BTCUSDT".into(),
                    ts_us: 120 * m,
                    rate: 0.001,
                    mark_price: Some(100.0),
                    rate_type: "Regular".into(),
                }]),
            )]);
            let funding_report = cache
                .rebuild(timeline_request(90 * m, 120 * m, vec![], vec![]), true)
                .unwrap();
            let funding = cache
                .estimate_funding_records(&funding_report, true, &rates)
                .unwrap()
                .records;
            assert_close(funding[0].strategies[INITIAL_POSITION_STRATEGY], 0.0);
            assert_close(funding[0].strategies["alpha"], -0.2);
            assert_close(funding[0].income_quote, -0.2);
            assert!(
                !funding[0]
                    .strategies
                    .keys()
                    .any(|s| is_system_position_close(s))
            );
        }
    }

    #[test]
    fn initial_system_close_does_not_cross_source_symbol_venue_or_named_strategy() {
        let config = app_config(vec![
            source("trade01", Some(0.0)),
            source("trade02", Some(0.0)),
        ]);
        let snapshots = Arc::new(BTreeMap::from([(
            "trade01".into(),
            position_snapshot("trade01", 1, 1.0, Some(100.0)),
        )]));
        let mut spot =
            strategy_event_at(4, 4, "BTCUSDT", 0, 2, 100.0, 1.0, "system_position_close");
        spot.from_key_text = "chase_exec:SYSTEM_POSITION_CLOSE".into();
        let histories = Arc::new(BTreeMap::from([
            (
                "trade01".into(),
                NavSourceHistory {
                    events: vec![
                        strategy_event_at(
                            2,
                            2,
                            "BTCUSDT",
                            1,
                            2,
                            100.0,
                            2.0,
                            "system_position_close",
                        ),
                        strategy_event_at(
                            3,
                            3,
                            "BTCUSDC",
                            1,
                            2,
                            100.0,
                            1.0,
                            "system_position_close",
                        ),
                        spot,
                        strategy_event_at(5, 5, "BTCUSDT", 1, 1, 100.0, 1.0, "alpha"),
                    ]
                    .into_iter()
                    .map(Arc::<NavEvent>::from)
                    .collect(),
                    ..Default::default()
                },
            ),
            (
                "trade02".into(),
                NavSourceHistory {
                    events: vec![strategy_event_at(
                        2,
                        2,
                        "BTCUSDT",
                        1,
                        2,
                        100.0,
                        1.0,
                        "system_position_close",
                    )]
                    .into_iter()
                    .map(Arc::<NavEvent>::from)
                    .collect(),
                    ..Default::default()
                },
            ),
        ]));
        let cache =
            NavTimelineCache::build(config, snapshots, Arc::new(BTreeMap::new()), histories)
                .unwrap();
        let state = &cache.sources[&("trade01".into(), true)].end_state;
        // Excess system quantity remains factual unassigned exposure; alpha's lot is intact.
        assert_close(
            state.strategy_states[&(INITIAL_POSITION_STRATEGY.into(), "BTCUSDT".into(), 1)]
                .report(None)
                .net_quantity,
            -1.0,
        );
        assert_close(
            state.strategy_states[&("alpha".into(), "BTCUSDT".into(), 1)]
                .report(None)
                .net_quantity,
            1.0,
        );
        assert!(state.strategy_states.contains_key(&(
            "system_position_close".into(),
            "BTCUSDC".into(),
            1
        )));
        assert!(state.strategy_states.contains_key(&(
            "SYSTEM_POSITION_CLOSE".into(),
            "BTC".into(),
            0
        )));
        let other = &cache.sources[&("trade02".into(), true)].end_state;
        assert!(other.strategy_states.contains_key(&(
            "system_position_close".into(),
            "BTCUSDT".into(),
            1
        )));
        assert!(
            !other
                .strategy_states
                .keys()
                .any(|(s, _, _)| s == INITIAL_POSITION_STRATEGY)
        );
    }

    #[test]
    fn ledger_positions_export_account_and_named_strategy_quantities() {
        let config = app_config(vec![
            source("fresh", Some(0.0)),
            source("anchored", Some(0.0)),
        ]);
        let snapshots = Arc::new(BTreeMap::from([(
            "anchored".into(),
            position_snapshot("anchored", 1, 1.0, Some(100.0)),
        )]));
        let events = || NavSourceHistory {
            events: vec![
                strategy_event_at(2, 2, "BTCUSDT", 1, 1, 100.0, 2.0, "alpha"),
                strategy_event_at(3, 3, "BTCUSDT", 1, 2, 110.0, 0.5, "beta"),
                strategy_event_at(4, 4, "BTCUSDT", 1, 2, 120.0, 0.25, "system_position_close"),
                strategy_event_at(5, 5, "ETHUSDT", 0, 1, 10.0, 3.0, "alpha"),
            ]
            .into_iter()
            .map(Arc::<NavEvent>::from)
            .collect(),
            ..Default::default()
        };
        let histories = Arc::new(BTreeMap::from([
            ("fresh".into(), events()),
            ("anchored".into(), events()),
        ]));
        let cache =
            NavTimelineCache::build(config, snapshots, Arc::new(BTreeMap::new()), histories)
                .unwrap();
        let ledgers = cache.ledger_positions();

        let fresh = &ledgers["fresh"];
        assert_close(fresh.accounts["BTCUSDT"].qty, 1.25);
        assert_eq!(fresh.accounts["BTCUSDT"].mark, Some(120.0));
        // Spot markets use the Exec target symbol.
        assert_close(fresh.accounts["ETH"].qty, 3.0);
        let strategies = fresh.strategies.as_ref().unwrap();
        assert_close(strategies["alpha"]["BTCUSDT"], 2.0);
        assert_close(strategies["alpha"]["ETH"], 3.0);
        assert_close(strategies["beta"]["BTCUSDT"], -0.5);
        assert!(!strategies.keys().any(|s| is_system_position_close(s)));

        // Account opening inventory without a strategy anchor is not comparable
        // per strategy, but the account ledger still includes it.
        let anchored = &ledgers["anchored"];
        assert_close(anchored.accounts["BTCUSDT"].qty, 2.25);
        assert!(anchored.strategies.is_none());
    }

    #[test]
    fn positions_at_an_instant_include_the_opening_and_only_earlier_fills() {
        let config = app_config(vec![source("anchored", Some(0.0))]);
        let snapshots = Arc::new(BTreeMap::from([(
            "anchored".into(),
            position_snapshot("anchored", 1, 1.0, Some(100.0)),
        )]));
        let history = NavSourceHistory {
            events: vec![
                strategy_event_at(2, 2, "BTCUSDT", 1, 1, 100.0, 0.1, "alpha"),
                strategy_event_at(3, 3, "BTCUSDT", 1, 1, 110.0, 0.2, "beta"),
                strategy_event_at(3, 4, "ETHUSDT", 1, 2, 10.0, 3.0, "alpha"),
                strategy_event_at(5, 5, "BTCUSDT", 1, 2, 120.0, 1.3, "system_position_close"),
            ]
            .into_iter()
            .map(Arc::<NavEvent>::from)
            .collect(),
            ..Default::default()
        };
        let histories = Arc::new(BTreeMap::from([("anchored".into(), history)]));
        let cache =
            NavTimelineCache::build(config, snapshots, Arc::new(BTreeMap::new()), histories)
                .unwrap();
        let at = |ts| cache.positions_at("anchored", ts).unwrap();
        let key = |symbol: &str| (symbol.to_owned(), 1);
        assert!(cache.positions_at("anchored", 0).is_err());
        assert_eq!(at(1), BTreeMap::from([(key("BTCUSDT"), 1.0)]));
        assert_eq!(at(2), BTreeMap::from([(key("BTCUSDT"), 1.1)]));
        // A flat market is left out, without float dust.
        assert_eq!(at(9), BTreeMap::from([(key("ETHUSDT"), -3.0)]));
        let end = &cache.ledger_positions()["anchored"].accounts;
        assert_close(end["ETHUSDT"].qty, at(9)[&key("ETHUSDT")]);
    }

    #[test]
    fn inactive_system_dust_is_hidden_but_its_historical_fill_is_retained() {
        let mut dust = strategy_event_at(
            10,
            10,
            "1000PEPEUSDC",
            1,
            1,
            0.004,
            1e-10,
            "system_position_close",
        );
        dust.order_type_code = INTERNAL_CROSS_ORDER_TYPE_CODE;
        let cache = minute_mark_fixture(vec![dust]);
        let history = cache
            .rebuild(timeline_request(10, 20, vec![], vec![]), true)
            .unwrap();
        assert_eq!(history.strategy_points.len(), 1);
        let later = cache
            .rebuild(timeline_request(11, 20, vec![], vec![]), true)
            .unwrap();
        assert!(later.strategy_points.is_empty());
        assert!(later.available_strategies.is_empty());
    }

    #[test]
    fn fractional_initial_closes_do_not_report_roundoff_as_open_exposure() {
        let config = app_config(vec![source("trade01", Some(0.0001))]);
        let snapshots = Arc::new(BTreeMap::from([(
            "trade01".into(),
            position_snapshot("trade01", 1, 1.157, Some(80_000.0)),
        )]));
        let histories = Arc::new(BTreeMap::from([(
            "trade01".into(),
            NavSourceHistory {
                events: (0..43)
                    .map(|i| {
                        Arc::<NavEvent>::from(strategy_event_at(
                            100 + i,
                            100 + i,
                            "BTCUSDT",
                            1,
                            2,
                            81_000.0,
                            1.157 / 43.0,
                            "system_position_close",
                        ))
                    })
                    .collect(),
                ..Default::default()
            },
        )]));
        let cache =
            NavTimelineCache::build(config, snapshots, Arc::new(BTreeMap::new()), histories)
                .unwrap();
        let report = cache
            .rebuild(timeline_request(1, 200, vec![], vec![]), true)
            .unwrap();
        let initial = &report.strategy_points[0];
        assert_eq!(initial.summary.fill_count, 43);
        assert_eq!(initial.symbol_count, 0);
        assert_eq!(initial.gross_position_value_quote, 0.0);
        assert_close(initial.summary.nav_change_before_fee_quote, 1_157.0);
        let later = cache
            .rebuild(timeline_request(200, 300, vec![], vec![]), true)
            .unwrap();
        assert!(later.available_strategies.is_empty());
    }

    #[test]
    fn timeline_symbol_selection_changes_only_the_portfolio_curve() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trade01");
        write_events(
            &path,
            &[
                event_at(1, 10, "BTCUSDT", 1, 1, 100.0, 1.0),
                event_at(2, 20, "BTCUSDT", 1, 2, 110.0, 1.0),
                event_at(3, 10, "ETHUSDT", 1, 1, 200.0, 1.0),
                event_at(4, 20, "ETHUSDT", 1, 2, 220.0, 1.0),
            ],
        );
        let report = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &app_config(vec![source_at("trade01", &path, 0.0)]),
            timeline_request(10, 30, Vec::new(), vec!["BTCUSDT".to_string()]),
            &SourcePositionSnapshots::new(),
        )
        .unwrap();

        assert_eq!(report.available_symbols, vec!["BTCUSDT", "ETHUSDT"]);
        assert_eq!(report.selected_symbols, vec!["BTCUSDT"]);
        assert_eq!(report.symbols.len(), 2);
        assert_eq!(report.symbol_points.len(), 1);
        assert_close(report.summary.nav_change_before_fee_quote, 10.0);
    }

    #[test]
    fn missing_rocksdb_directory_is_an_empty_source_not_an_error() {
        let missing = tempfile::tempdir().unwrap().path().join("absent_persist");
        let config = app_config(vec![source_at("trade01", &missing, 0.0)]);
        let report =
            rebuild_nav_from_rocksdb_with_snapshots(&config, &[], &SourcePositionSnapshots::new())
                .unwrap();
        assert_eq!(report.sources.len(), 1);
        assert_eq!(report.sources[0].source_id, "trade01");
        assert_eq!(report.sources[0].totals.fill_count, 0);
        assert_eq!(report.aggregate.totals.fill_count, 0);

        let timeline = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &config,
            timeline_request(1, 2, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
        )
        .unwrap();
        assert_eq!(timeline.selected_source_ids, vec!["trade01".to_string()]);
        assert_eq!(timeline.summary.fill_count, 0);
        assert!(timeline.available_symbols.is_empty());
    }

    #[test]
    fn all_disabled_sources_rebuild_an_empty_nav_report() {
        let mut disabled = source_at("trade01", tempfile::tempdir().unwrap().path(), 0.0);
        disabled.enabled = false;
        let report = rebuild_nav_from_rocksdb_with_snapshots(
            &app_config(vec![disabled]),
            &[],
            &SourcePositionSnapshots::new(),
        )
        .unwrap();
        assert!(report.sources.is_empty());
        assert_eq!(report.aggregate.totals.fill_count, 0);
    }

    #[test]
    fn timeline_never_matches_positions_between_sources() {
        let temp = tempfile::tempdir().unwrap();
        let trade01_path = temp.path().join("trade01");
        let trade02_path = temp.path().join("trade02");
        write_events(
            &trade01_path,
            &[event_at(1, 1, "BTCUSDT", 1, 1, 100.0, 1.0)],
        );
        write_events(
            &trade02_path,
            &[event_at(1, 1, "BTCUSDT", 1, 2, 110.0, 1.0)],
        );
        let report = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &app_config(vec![
                source_at("trade01", &trade01_path, 0.0),
                source_at("trade02", &trade02_path, 0.0),
            ]),
            timeline_request(1, 2, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
        )
        .unwrap();
        let btc = &report.symbols[0];

        assert_eq!(btc.source_count, 2);
        assert_close(btc.totals.realized_pnl_before_fee_quote, 0.0);
        assert_close(btc.long_quantity, 1.0);
        assert_close(btc.short_quantity, 1.0);
    }

    #[test]
    fn timeline_activates_each_source_snapshot_before_its_later_fills() {
        let temp = tempfile::tempdir().unwrap();
        let early_path = temp.path().join("early");
        let snapshot_path = temp.path().join("snapshot");
        write_events(&early_path, &[event_at(1, 50, "ETHUSDT", 1, 1, 200.0, 1.0)]);
        write_events(
            &snapshot_path,
            &[event_at(2, 150, "BTCUSDT", 1, 2, 110.0, 1.0)],
        );
        let mut snapshots = SourcePositionSnapshots::new();
        snapshots.insert(
            "snapshot".to_string(),
            position_snapshot("snapshot", 100, 1.0, Some(100.0)),
        );
        let report = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &app_config(vec![
                source_at("early", &early_path, 0.0),
                source_at("snapshot", &snapshot_path, 0.0),
            ]),
            timeline_request(50, 200, Vec::new(), vec!["BTCUSDT".to_string()]),
            &snapshots,
        )
        .unwrap();
        let btc = report
            .symbols
            .iter()
            .find(|symbol| symbol.symbol == "BTCUSDT")
            .unwrap();

        assert_close(btc.totals.realized_pnl_before_fee_quote, 10.0);
        assert_close(btc.net_quantity, 0.0);
        assert_close(report.summary.nav_change_before_fee_quote, 10.0);
    }

    #[test]
    fn timeline_returns_window_bounds_and_fifteen_minute_ticks() {
        const MINUTE_US: i64 = 60 * 1_000_000;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trade01");
        write_events(
            &path,
            &[event_at(1, 100 * 1_000_000, "BTCUSDT", 1, 1, 100.0, 1.0)],
        );
        let report = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &app_config(vec![source_at("trade01", &path, 0.0)]),
            timeline_request(100 * 1_000_000, 1_810 * 1_000_000, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
        )
        .unwrap();
        let timestamps = report
            .points
            .iter()
            .map(|point| point.ts_us)
            .collect::<Vec<_>>();

        assert_eq!(
            timestamps,
            vec![
                100 * 1_000_000,
                15 * MINUTE_US,
                30 * MINUTE_US,
                1_810 * 1_000_000,
            ]
        );
    }

    #[test]
    fn timeline_can_sample_at_four_hour_boundaries() {
        const HOUR_US: i64 = 3_600_000_000;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trade01");
        write_events(&path, &[event_at(1, HOUR_US, "BTCUSDT", 1, 1, 100.0, 1.0)]);
        let mut request = timeline_request(HOUR_US, 10 * HOUR_US, Vec::new(), Vec::new());
        request.tick_interval_us = Some(4 * HOUR_US);
        let report = rebuild_nav_timeline_from_rocksdb_with_snapshots(
            &app_config(vec![source_at("trade01", &path, 0.0)]),
            request,
            &SourcePositionSnapshots::new(),
        )
        .unwrap();
        assert_eq!(
            report
                .points
                .iter()
                .map(|point| point.ts_us)
                .collect::<Vec<_>>(),
            vec![HOUR_US, 4 * HOUR_US, 8 * HOUR_US, 10 * HOUR_US]
        );
    }

    #[test]
    fn cached_history_rebuild_does_not_reopen_rocksdb() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trade01");
        let moved_path = temp.path().join("trade01-moved");
        write_events(&path, &[event_at(1, 100, "BTCUSDT", 1, 1, 100.0, 1.0)]);
        let config = app_config(vec![source_at("trade01", &path, 0.0)]);
        let histories = load_nav_source_histories(&config, &[]).unwrap();
        std::fs::rename(&path, &moved_path).unwrap();

        let report = rebuild_nav_timeline_from_histories_with_snapshots(
            &config,
            timeline_request(100, 200, Vec::new(), Vec::new()),
            &SourcePositionSnapshots::new(),
            &histories,
        )
        .unwrap();

        assert_eq!(report.summary.fill_count, 1);
        assert_eq!(report.available_symbols, vec!["BTCUSDT".to_string()]);
    }

    #[test]
    fn uninitialized_source_directory_is_an_empty_history() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("trade08");
        std::fs::create_dir_all(&path).unwrap();
        let config = app_config(vec![source_at("trade08", &path, 0.0)]);

        let histories = load_nav_source_histories(&config, &[]).unwrap();

        assert!(histories["trade08"].events.is_empty());
        assert!(histories["trade08"].liquidity_by_order.is_empty());
    }

    #[test]
    fn same_timestamp_timeline_points_are_replaced() {
        let mut points = vec![NavTimelinePoint {
            ts_us: 10,
            gross_position_value_quote: 0.0,
            net_position_value_quote: 0.0,
            totals: NavTotals::default(),
        }];
        let replacement = NavTimelinePoint {
            ts_us: 10,
            gross_position_value_quote: 0.0,
            net_position_value_quote: 0.0,
            totals: NavTotals {
                nav_change_before_fee_quote: 12.0,
                ..NavTotals::default()
            },
        };

        push_or_replace_timeline_point(&mut points, replacement);

        assert_eq!(points, vec![replacement]);
    }

    #[test]
    fn rebuilds_from_rocksdb_without_reading_the_database_url() {
        let temp = tempfile::tempdir().unwrap();
        let mut options = Options::default();
        options.create_if_missing(true);
        options.create_missing_column_families(true);
        let db = DB::open_cf_descriptors(
            &options,
            temp.path(),
            vec![ColumnFamilyDescriptor::new(
                UNIFORM_ORDERS_CF,
                Options::default(),
            )],
        )
        .unwrap();
        let column_family = db.cf_handle(UNIFORM_ORDERS_CF).unwrap();
        for fill in [
            event(1, "BTCUSDT", 1, 1, 100.0, 1.0),
            event(2, "BTCUSDT", 1, 2, 110.0, 1.0),
        ] {
            db.put_cf(
                column_family,
                fill.record_key.as_bytes(),
                encode_event(&fill),
            )
            .unwrap();
        }

        let source = SourceConfig {
            kind: Default::default(),
            rocksdb_path: temp.path().to_path_buf(),
            ..source("trade01", Some(0.001))
        };
        let config = AppConfig {
            mode: Default::default(),
            accounts: Default::default(),
            database: DatabaseConfig {
                url_env: "CTA_NAV_TEST_DATABASE_URL_MUST_NOT_BE_READ".to_string(),
                max_connections: 1,
            },
            dashboard: DashboardConfig::default(),
            order_config: OrderConfigSettings::default(),
            redis: crate::config::RedisSettings::default(),
            kline: crate::config::KlineConfig::default(),
            monitor: crate::config::MonitorConfig::default(),
            treasury: crate::config::TreasuryConfig::default(),
            funding: Default::default(),
            funding_rates: Default::default(),
            archive: Default::default(),
            sources: vec![source],
        };

        let report = rebuild_nav_from_rocksdb(&config, &[]).unwrap();

        assert_eq!(report.source_count, 1);
        assert_close(report.aggregate.totals.nav_change_before_fee_quote, 10.0);
        assert_close(report.aggregate.totals.nav_change_after_fee_quote, 9.79);
    }

    fn history_event_timestamps(history: &NavSourceHistory) -> Vec<i64> {
        history
            .events
            .iter()
            .map(|event| event.record_key().parse::<i64>().unwrap())
            .collect()
    }

    #[test]
    fn nav_history_store_merges_only_new_records() {
        let temp = tempfile::tempdir().unwrap();
        let config = app_config(vec![source_at("trade01", temp.path(), 0.0)]);
        write_events(
            temp.path(),
            &[
                event(100, "BTCUSDT", 1, 1, 100.0, 1.0),
                event(300, "BTCUSDT", 1, 1, 300.0, 1.0),
            ],
        );
        let mut store = NavHistoryStore::default();

        let histories = store.refresh(&config).unwrap();
        assert_eq!(history_event_timestamps(&histories["trade01"]), [100, 300]);

        // A refresh without new writes must not duplicate events.
        let histories = store.refresh(&config).unwrap();
        assert_eq!(history_event_timestamps(&histories["trade01"]), [100, 300]);

        // Keys committed inside the overlap window and past it are merged in
        // key order without re-reading already merged records.
        write_events(
            temp.path(),
            &[
                event(200, "BTCUSDT", 1, 1, 200.0, 1.0),
                event(400, "BTCUSDT", 1, 1, 400.0, 1.0),
            ],
        );
        let histories = store.refresh(&config).unwrap();
        assert_eq!(
            history_event_timestamps(&histories["trade01"]),
            [100, 200, 300, 400]
        );

        let histories = store.refresh(&config).unwrap();
        assert_eq!(
            history_event_timestamps(&histories["trade01"]),
            [100, 200, 300, 400]
        );
    }

    #[test]
    fn nav_history_store_rescans_a_recreated_database() {
        let temp = tempfile::tempdir().unwrap();
        let config = app_config(vec![source_at("trade01", temp.path(), 0.0)]);
        write_events(temp.path(), &[event(1, "BTCUSDT", 1, 1, 100.0, 1.0)]);
        let mut store = NavHistoryStore::default();
        let histories = store.refresh(&config).unwrap();
        assert_eq!(history_event_timestamps(&histories["trade01"]), [1]);

        std::fs::remove_dir_all(temp.path()).unwrap();
        write_events(
            temp.path(),
            &[
                event(5, "BTCUSDT", 1, 1, 500.0, 1.0),
                event(6, "BTCUSDT", 1, 1, 600.0, 1.0),
            ],
        );
        let histories = store.refresh(&config).unwrap();
        assert_eq!(history_event_timestamps(&histories["trade01"]), [5, 6]);
    }

    #[test]
    fn nav_history_store_picks_up_a_database_created_later() {
        let temp = tempfile::tempdir().unwrap();
        let absent = temp.path().join("absent_persist");
        let config = app_config(vec![source_at("trade01", &absent, 0.0)]);
        let mut store = NavHistoryStore::default();
        let histories = store.refresh(&config).unwrap();
        assert!(histories["trade01"].events.is_empty());

        write_events(&absent, &[event(1, "BTCUSDT", 1, 1, 100.0, 1.0)]);
        let histories = store.refresh(&config).unwrap();
        assert_eq!(history_event_timestamps(&histories["trade01"]), [1]);
    }

    #[test]
    fn nav_history_store_keeps_checkpoints_after_a_failed_refresh() {
        let temp = tempfile::tempdir().unwrap();
        let config = app_config(vec![source_at("trade01", temp.path(), 0.0)]);
        write_events(temp.path(), &[event(1, "BTCUSDT", 1, 1, 100.0, 1.0)]);
        let mut store = NavHistoryStore::default();
        store.refresh(&config).unwrap();

        let repaired = event(2, "BTCUSDT", 1, 1, 101.0, 1.0);
        write_raw_uniform_record(temp.path(), &repaired.record_key, b"not-a-record");
        assert!(store.refresh(&config).is_err());

        write_raw_uniform_record(temp.path(), &repaired.record_key, &encode_event(&repaired));
        let histories = store.refresh(&config).unwrap();
        assert_eq!(history_event_timestamps(&histories["trade01"]), [1, 2]);
        let histories = store.refresh(&config).unwrap();
        assert_eq!(history_event_timestamps(&histories["trade01"]), [1, 2]);
    }

    #[test]
    fn nav_history_store_keeps_other_sources_when_one_is_missing() {
        let temp = tempfile::tempdir().unwrap();
        let absent = temp.path().join("absent_persist");
        let config = app_config(vec![
            source_at("trade01", temp.path(), 0.0),
            source_at("trade02", &absent, 0.0),
        ]);
        write_events(temp.path(), &[event(1, "BTCUSDT", 1, 1, 100.0, 1.0)]);
        let mut store = NavHistoryStore::default();

        let histories = store.refresh(&config).unwrap();
        assert_eq!(history_event_timestamps(&histories["trade01"]), [1]);
        assert!(histories["trade02"].events.is_empty());
    }

    #[test]
    fn strategy_only_initial_position_preserves_nav_direction_and_history_start() {
        let config = app_config(vec![source("trade01", Some(0.0))]);
        let histories = NavSourceHistories::from([(
            "trade01".into(),
            NavSourceHistory {
                events: vec![
                    strategy_event_at(10, 10, "BTCUSDT", 1, 2, 100.0, 5.0, "alpha"),
                    strategy_event_at(20, 20, "BTCUSDT", 1, 1, 110.0, 1.0, "alpha"),
                ]
                .into_iter()
                .map(Arc::<NavEvent>::from)
                .collect(),
                ..Default::default()
            },
        )]);
        let strategies = SourceStrategyPositionSnapshots::from([(
            "trade01".into(),
            strategy_position_snapshot("trade01", 1, vec![("alpha", "BTCUSDT", 10.0, 100.0)]),
        )]);
        let cache = NavTimelineCache::build(
            config,
            Arc::new(BTreeMap::new()),
            Arc::new(strategies),
            Arc::new(histories),
        )
        .unwrap();
        assert_eq!(cache.start_ts_us("trade01", 20, true), Some(1));
        assert_eq!(cache.start_ts_us("trade01", 20, false), Some(10));
        assert_eq!(cache.start_ts_us("unknown", 20, true), None);
        let request = timeline_request(10, 20, vec!["trade01".into()], Vec::new());
        let with_opening = cache.rebuild(request.clone(), true).unwrap();
        let from_zero = cache.rebuild(request, false).unwrap();
        assert_close(with_opening.summary.nav_change_after_fee_quote, 50.0);
        assert_close(from_zero.summary.nav_change_after_fee_quote, -50.0);
        assert_eq!(
            with_opening.summary.fill_count,
            from_zero.summary.fill_count
        );
    }

    #[test]
    fn cached_fifo_checkpoints_match_full_replay_at_boundaries_and_with_strategy_residuals() {
        const HOUR: i64 = 3_600_000_000;
        let midnight = crate::funding_daily::day_start(1_790_000_000_000_000);
        let config = app_config(vec![
            source("trade01", Some(0.0002)),
            source("trade02", Some(-0.0001)),
        ]);
        let mut histories = NavSourceHistories::new();
        for (source_index, source) in config.sources.iter().enumerate() {
            let events = (0..320)
                .map(|index| {
                    let ts = midnight + index * 300_000_000;
                    let symbol = ["BTCUSDT", "ETHUSDT", "SOLUSDT"][(index % 3) as usize];
                    let strategy = ["alpha", "beta", "system_position_close"][(index % 3) as usize];
                    strategy_event_at(
                        midnight + 100_000_000_000 - index,
                        ts,
                        symbol,
                        1,
                        if index % 5 == 0 { 2 } else { 1 },
                        100.0 + (index % 7) as f64,
                        0.1 + source_index as f64,
                        strategy,
                    )
                })
                .map(Arc::<NavEvent>::from)
                .collect::<im::Vector<_>>();
            histories.insert(
                source.id.clone(),
                NavSourceHistory {
                    events,
                    liquidity_by_order: LiquidityByOrder::new(),
                    ..Default::default()
                },
            );
        }
        let snapshots = Arc::new(BTreeMap::from([(
            "trade01".into(),
            position_snapshot("trade01", midnight, 2.0, Some(99.0)),
        )]));
        let strategy_snapshots = Arc::new(BTreeMap::from([(
            "trade01".into(),
            strategy_position_snapshot("trade01", midnight, vec![("alpha", "BTCUSDT", 1.0, 99.0)]),
        )]));
        let histories = Arc::new(histories);
        let cache = NavTimelineCache::build(
            config.clone(),
            snapshots.clone(),
            strategy_snapshots.clone(),
            histories.clone(),
        )
        .unwrap();
        assert_eq!(
            cache.dashboard_report(),
            rebuild_nav_from_histories_with_strategy_snapshots(
                &config,
                &[],
                &snapshots,
                &strategy_snapshots,
                &histories,
            )
            .unwrap()
        );
        let no_strategy_snapshots = BTreeMap::new();
        for allocation in [false, true] {
            for offset in [
                0,
                6 * HOUR - 1,
                6 * HOUR,
                6 * HOUR + 1,
                12 * HOUR,
                18 * HOUR,
                24 * HOUR,
            ] {
                let start = midnight + offset;
                let request = timeline_request(
                    start,
                    start + HOUR,
                    vec!["trade01".into(), "trade02".into()],
                    Vec::new(),
                );
                let expected = rebuild_nav_timeline_from_histories_with_strategy_snapshots(
                    &config,
                    request.clone(),
                    &snapshots,
                    if allocation {
                        &strategy_snapshots
                    } else {
                        &no_strategy_snapshots
                    },
                    &histories,
                )
                .unwrap();
                let actual = cache.rebuild(request.clone(), allocation).unwrap();
                assert_eq!(actual.as_ref(), &expected);
                assert!(Arc::ptr_eq(
                    &actual,
                    &cache.rebuild(request, allocation).unwrap()
                ));
            }
        }
        for source in cache.sources.values() {
            let times: Vec<_> = source.checkpoints.iter().map(|cp| cp.ts_us).collect();
            assert_eq!(times, [6, 12, 18, 24].map(|hour| midnight + hour * HOUR));
        }
    }

    #[test]
    fn fifo_cache_new_generation_repairs_late_fills_and_fee_changes() {
        let mut config = app_config(vec![source("trade01", Some(0.0002))]);
        let make_histories = |late: bool| {
            let mut events = vec![
                event(1, "BTCUSDT", 1, 1, 100.0, 2.0),
                event(8_000_000_000, "BTCUSDT", 1, 2, 110.0, 1.0),
            ];
            if late {
                events.push(event_at(
                    9_000_000_000,
                    2_000_000_000,
                    "BTCUSDT",
                    1,
                    2,
                    105.0,
                    1.0,
                ));
            }
            Arc::new(BTreeMap::from([(
                "trade01".into(),
                NavSourceHistory {
                    events: events.into_iter().map(Arc::<NavEvent>::from).collect(),
                    liquidity_by_order: LiquidityByOrder::new(),
                    ..Default::default()
                },
            )]))
        };
        let snapshots = Arc::new(BTreeMap::new());
        let strategies = Arc::new(BTreeMap::new());
        let cache = NavTimelineCache::build(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            make_histories(false),
        )
        .unwrap();
        let request = timeline_request(
            3_600_000_000,
            9_000_000_000,
            vec!["trade01".into()],
            Vec::new(),
        );
        let old = cache.rebuild(request.clone(), false).unwrap();
        config.sources[0].estimated_fee_rate = Some(-0.0001);
        let histories = make_histories(true);
        let repaired = NavTimelineCache::build(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            histories.clone(),
        )
        .unwrap()
        .rebuild(request.clone(), false)
        .unwrap();
        let expected = rebuild_nav_timeline_from_histories_with_snapshots(
            &config, request, &snapshots, &histories,
        )
        .unwrap();
        assert_eq!(repaired.as_ref(), &expected);
        assert_ne!(old.summary, repaired.summary);
    }

    #[test]
    fn compact_event_preserves_scratch_bytes_and_fifo_ties() {
        let mut order = strategy_event_at(
            123,
            0,
            "BTCUSDT",
            1,
            2,
            87.12345678901234,
            0.000000123456789,
            "跨市场策略_very_long_strategy_name",
        );
        order.record_key = "成交来源记录_长标识_1234567890".into();
        let event = NavEvent::from(order.clone());
        let legacy = (
            &order.record_key,
            order.event_ts_us,
            order.create_ts_us,
            order.update_ts_us,
            order.signal_ts_us,
            &order.symbol,
            order.client_order_id,
            order.venue_code,
            &order.venue,
            order.order_type_code,
            order.side_code,
            order.price.to_bits(),
            order.amount_update.to_bits(),
            &order.from_key_text,
            order.fill_liquidity,
            Option::<crate::model::FillLiquidity>::None,
        );
        let bytes = rmp_serde::to_vec(&legacy).unwrap();
        assert_eq!(rmp_serde::to_vec(&event).unwrap(), bytes);
        assert_eq!(rmp_serde::from_slice::<NavEvent>(&bytes).unwrap(), event);
        let scratch = serde_json::to_vec(&event).unwrap();
        assert_eq!(serde_json::from_slice::<NavEvent>(&scratch).unwrap(), event);
        let fill = PreparedFill {
            event: Arc::new(event),
            side: Side::Sell,
            liquidity: LiquidityRole::Maker,
            initial_position_close: false,
        };
        assert_eq!(fill.fill_ts_us(), order.event_ts_us);
        let mut later = fill.clone();
        let mut key = fill.event.record_key();
        key.push('a');
        Arc::make_mut(&mut later.event).set_record_key(key);
        assert_eq!(fill_order(&fill, &later), Ordering::Less);
        Arc::make_mut(&mut later.event).update_ts_us = 42;
        assert_eq!(later.fill_ts_us(), 42);
        assert_eq!(fill_order(&fill, &later), Ordering::Greater);
    }

    #[test]
    #[ignore = "resident FIFO history and a seven-day query; run alone on Linux"]
    fn resident_fifo_week_benchmark() {
        use sha2::{Digest, Sha256};
        let anon_before = crate::analysis::test_anon_kib();
        let start = 1_790_000_000_000_000;
        let span = 7 * crate::kline::DAY_US;
        let symbols = (0..16).map(|i| format!("ASSET{i}USDT")).collect::<Vec<_>>();
        let events = (0..200_000_i64)
            .map(|i| {
                let ts = start + i * (span / 200_000);
                let symbol = &symbols[(i / 2 % 16) as usize];
                let strategy = if i / 32 % 2 == 0 {
                    "alpha"
                } else {
                    "long_strategy_name_abcdef"
                };
                Arc::<NavEvent>::from(strategy_event_at(
                    ts,
                    ts,
                    symbol,
                    1,
                    if i % 2 == 0 { 1 } else { 2 },
                    100.0 + (i % 13) as f64,
                    0.125,
                    strategy,
                ))
            })
            .collect();
        let config = app_config(vec![source("trade01", Some(0.0002))]);
        let histories = Arc::new(BTreeMap::from([(
            "trade01".into(),
            NavSourceHistory {
                events,
                ..Default::default()
            },
        )]));
        let cache =
            NavTimelineCache::build(config, Arc::default(), Arc::default(), histories).unwrap();
        let resident = crate::analysis::test_anon_kib() - anon_before;
        let mut request = timeline_request(start, start + span, vec!["trade01".into()], vec![]);
        request.tick_interval_us = Some(30 * crate::kline::MINUTE_US);
        let query = Instant::now();
        let report = cache.rebuild(request, true).unwrap();
        let elapsed = query.elapsed();
        assert_eq!(report.summary.fill_count, 200_000);
        // The reference digest predates real venue names in this fixture.
        let json = serde_json::to_string(report.as_ref()).unwrap();
        let digest = Sha256::digest(json.replace("BinanceFutures", "venue-1"));
        assert_eq!(
            format!("{digest:x}"),
            "d0a381ceabfca41184f27fcbbcfa75949a4b168f7e275cd68e93174aeaea6ec0"
        );
        println!(
            "fills=200000 rss_anon_growth_kib={resident} prepared_row_bytes={} query_ms={} report_sha256={digest:x}",
            std::mem::size_of::<PreparedFill>(),
            elapsed.as_millis()
        );
    }

    #[test]
    #[ignore = "thirty-day historical FIFO query; run alone on Linux"]
    fn thirty_day_query_memory_benchmark() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::TempDir::new().unwrap();
        let exec = dir.path().join("exec");
        let config = app_config(vec![source_at("trade01", &exec, 0.0002)]);
        let day = crate::kline::DAY_US;
        let start = crate::funding_daily::day_start(1_790_000_000_000_000);
        let end = start + 33 * day;
        let db = open_uniform_orders_db(&exec);
        let cf = db.cf_handle(UNIFORM_ORDERS_CF).unwrap();
        for d in 0..33 {
            let mut batch = rocksdb::WriteBatch::default();
            for n in 0..6000 {
                let ts = start + d * day + n * (day / 6000) + 1;
                let mut event = strategy_event_at(
                    ts,
                    ts,
                    &format!("S{}USDT", n / 2 % 16),
                    1,
                    if n % 2 == 0 { 1 } else { 2 },
                    100.0 + (n % 17) as f64,
                    0.125,
                    if n / 32 % 2 == 0 { "alpha" } else { "beta" },
                );
                event.fill_liquidity = Some(crate::model::FillLiquidity::Maker);
                batch.put_cf(cf, event.record_key.as_bytes(), encode_event(&event));
            }
            db.write(batch).unwrap();
        }
        drop(db);
        let manager = crate::manager_db::ManagerDb::open(&dir.path().join("manager")).unwrap();
        let cache = NavTimelineCache::refresh_daily(
            config,
            Arc::default(),
            Arc::default(),
            &BTreeMap::new(),
            &mut NavHistoryStore::default(),
            None,
            Arc::new(daily::DailyFifoStore::open(manager).unwrap()),
            end,
        )
        .unwrap();
        let mut request = timeline_request(end - 30 * day, end, vec!["trade01".into()], vec![]);
        request.tick_interval_us = Some(60 * crate::kline::MINUTE_US);
        assert!(cache.needs_history(&request.selected_source_ids, request.start_ts_us));
        let before = crate::analysis::test_anon_kib();
        let began = Instant::now();
        let (report, peak) = std::thread::scope(|s| {
            use std::sync::mpsc::{RecvTimeoutError, channel};
            let (finish, done) = channel::<()>();
            let sampler = s.spawn(move || {
                let mut peak = before;
                loop {
                    peak = peak.max(crate::analysis::test_anon_kib());
                    if done.recv_timeout(std::time::Duration::from_millis(2))
                        != Err(RecvTimeoutError::Timeout)
                    {
                        return peak;
                    }
                }
            });
            let report = cache.rebuild(request, true);
            drop(finish);
            (report.unwrap(), sampler.join().unwrap())
        });
        let elapsed = began.elapsed();
        assert_eq!(report.summary.fill_count, 180_000);
        let digest = Sha256::digest(serde_json::to_vec(report.as_ref()).unwrap());
        assert_eq!(
            format!("{digest:x}"),
            "08aca45293d8ea7f75de3c382c679c69e66f49dd525656ace460cc6e3415b6cb"
        );
        println!(
            "fills=180000 before_anon_kib={before} query_peak_anon_kib={peak} query_growth_kib={} elapsed_ms={} report_sha256={digest:x}",
            peak - before,
            elapsed.as_millis()
        );
    }

    #[test]
    #[ignore = "opt-in memory and refresh benchmark"]
    fn nav_cache_refresh_benchmark() {
        let config = app_config(vec![source("trade01", Some(0.0002))]);
        let events = (0..60_000)
            .map(|index| {
                strategy_event_at(
                    1 + index * 10_000_000,
                    1 + index * 10_000_000,
                    ["BTCUSDT", "ETHUSDT", "SOLUSDT"][(index % 3) as usize],
                    1,
                    1,
                    100.0 + (index % 7) as f64,
                    0.1,
                    ["alpha", "beta", "gamma", "delta"][(index % 4) as usize],
                )
            })
            .map(Arc::<NavEvent>::from)
            .collect();
        let histories = Arc::new(BTreeMap::from([(
            "trade01".into(),
            NavSourceHistory {
                events,
                ..Default::default()
            },
        )]));
        let snapshots = Arc::new(BTreeMap::new());
        let strategies = Arc::new(BTreeMap::new());
        let started = Instant::now();
        let first = NavTimelineCache::build(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            histories.clone(),
        )
        .unwrap();
        let first_ms = started.elapsed().as_millis();
        let started = Instant::now();
        let second =
            NavTimelineCache::refresh(config, snapshots, strategies, histories, Some(&first))
                .unwrap();
        let refresh_ms = started.elapsed().as_millis();
        assert_eq!(first.dashboard_report(), second.dashboard_report());
        let memory = std::fs::read_to_string("/proc/self/status").unwrap();
        println!(
            "first_build_ms={first_ms} refresh_ms={refresh_ms} {}",
            memory
                .lines()
                .filter(|line| line.starts_with("VmRSS:") || line.starts_with("VmHWM:"))
                .collect::<Vec<_>>()
                .join(" ")
        );
    }

    fn assert_refreshed_cache_matches_full(
        cache: &NavTimelineCache,
        config: &AppConfig,
        snapshots: &Arc<SourcePositionSnapshots>,
        strategies: &Arc<SourceStrategyPositionSnapshots>,
        histories: &Arc<NavSourceHistories>,
    ) {
        let full = NavTimelineCache::build(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            histories.clone(),
        )
        .unwrap();
        assert_eq!(cache.dashboard_report(), full.dashboard_report());
        for allocation in [false, true] {
            for start in [
                1,
                CHECKPOINT_US - 1,
                CHECKPOINT_US,
                CHECKPOINT_US + 1,
                7 * CHECKPOINT_US,
            ] {
                for symbols in [Vec::new(), vec!["BTCUSDT".into()]] {
                    let request = timeline_request(
                        start,
                        18 * CHECKPOINT_US,
                        vec!["trade01".into()],
                        symbols,
                    );
                    match (
                        cache.rebuild(request.clone(), allocation),
                        full.rebuild(request, allocation),
                    ) {
                        (Ok(cached), Ok(rebuilt)) => assert_eq!(cached.as_ref(), rebuilt.as_ref()),
                        (Err(cached), Err(rebuilt)) => {
                            assert_eq!(cached.to_string(), rebuilt.to_string())
                        }
                        results => panic!("incremental/full result mismatch: {results:?}"),
                    }
                }
            }
        }
    }

    #[test]
    fn fifo_refresh_shares_fixed_history_and_replays_appends_and_late_fills() {
        let temp = tempfile::tempdir().unwrap();
        let config = app_config(vec![source_at("trade01", temp.path(), 0.0002)]);
        let events = (0..360)
            .map(|index| {
                strategy_event_at(
                    2 + index * (CHECKPOINT_US / 30),
                    2 + index * (CHECKPOINT_US / 30),
                    ["BTCUSDT", "ETHUSDT"][(index % 2) as usize],
                    1,
                    if index % 5 == 0 { 2 } else { 1 },
                    100.0 + (index % 13) as f64,
                    0.3,
                    ["alpha", "beta", "system_position_close"][(index % 3) as usize],
                )
            })
            .collect::<Vec<_>>();
        write_events(temp.path(), &events);
        let snapshots = Arc::new(BTreeMap::from([(
            "trade01".into(),
            position_snapshot("trade01", 1, 2.0, Some(99.0)),
        )]));
        let strategies = Arc::new(BTreeMap::from([(
            "trade01".into(),
            strategy_position_snapshot("trade01", 1, vec![("alpha", "BTCUSDT", 2.0, 99.0)]),
        )]));
        let mut store = NavHistoryStore::default();
        let histories = Arc::new(store.refresh(&config).unwrap());
        let original = NavTimelineCache::build(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            histories,
        )
        .unwrap();
        let original_report = original.dashboard_report();
        let histories = Arc::new(store.refresh(&config).unwrap());
        let unchanged = NavTimelineCache::refresh(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            histories,
            Some(&original),
        )
        .unwrap();
        for allocation in [false, true] {
            assert!(Arc::ptr_eq(
                &original.sources[&("trade01".into(), allocation)],
                &unchanged.sources[&("trade01".into(), allocation)]
            ));
        }
        assert!(Arc::ptr_eq(&original.results, &unchanged.results));

        write_events(
            temp.path(),
            &[strategy_event_at(
                16 * CHECKPOINT_US,
                16 * CHECKPOINT_US,
                "BTCUSDT",
                1,
                2,
                120.0,
                0.7,
                "alpha",
            )],
        );
        let histories = Arc::new(store.refresh(&config).unwrap());
        let appended = NavTimelineCache::refresh(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            histories.clone(),
            Some(&unchanged),
        )
        .unwrap();
        assert_refreshed_cache_matches_full(
            &appended,
            &config,
            &snapshots,
            &strategies,
            &histories,
        );
        for allocation in [false, true] {
            let key = ("trade01".into(), allocation);
            assert_eq!(appended.sources[&key].replayed_fills, 1);
            assert!(Arc::ptr_eq(
                &original.sources[&key].checkpoints[0],
                &appended.sources[&key].checkpoints[0]
            ));
        }

        write_events(
            temp.path(),
            &[strategy_event_at(
                17 * CHECKPOINT_US,
                7 * CHECKPOINT_US,
                "BTCUSDT",
                1,
                2,
                108.0,
                0.25,
                "beta",
            )],
        );
        let histories = Arc::new(store.refresh(&config).unwrap());
        let repaired = NavTimelineCache::refresh(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            histories.clone(),
            Some(&appended),
        )
        .unwrap();
        assert_refreshed_cache_matches_full(
            &repaired,
            &config,
            &snapshots,
            &strategies,
            &histories,
        );
        for allocation in [false, true] {
            let key = ("trade01".into(), allocation);
            assert!(
                repaired.sources[&key].replayed_fills
                    < repaired.sources[&key].prepared.fill_events.len()
            );
            for (old, new) in appended.sources[&key]
                .checkpoints
                .iter()
                .zip(&repaired.sources[&key].checkpoints)
            {
                if old.ts_us <= 7 * CHECKPOINT_US {
                    assert!(Arc::ptr_eq(old, new));
                }
            }
        }
        assert_eq!(original.dashboard_report(), original_report);
        let mut fees = config.clone();
        fees.sources[0].maker_fee_rate = Some(-0.0001);
        let revalued = NavTimelineCache::refresh(
            fees.clone(),
            snapshots.clone(),
            strategies.clone(),
            histories.clone(),
            Some(&repaired),
        )
        .unwrap();
        assert_refreshed_cache_matches_full(&revalued, &fees, &snapshots, &strategies, &histories);
        assert!(!Arc::ptr_eq(
            &repaired.sources[&("trade01".into(), false)].checkpoints[0],
            &revalued.sources[&("trade01".into(), false)].checkpoints[0]
        ));
    }

    #[test]
    fn fifo_refresh_rebuilds_implicit_snapshot_reference_for_an_earlier_fill() {
        let temp = tempfile::tempdir().unwrap();
        let config = app_config(vec![source_at("trade01", temp.path(), 0.0002)]);
        write_events(
            temp.path(),
            &[event_at(
                4 * CHECKPOINT_US,
                4 * CHECKPOINT_US,
                "BTCUSDT",
                1,
                1,
                100.0,
                1.0,
            )],
        );
        let snapshots = Arc::new(BTreeMap::from([(
            "trade01".into(),
            position_snapshot("trade01", 1, 2.0, None),
        )]));
        let strategies = Arc::new(BTreeMap::new());
        let mut store = NavHistoryStore::default();
        let original = NavTimelineCache::build(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            Arc::new(store.refresh(&config).unwrap()),
        )
        .unwrap();
        write_events(
            temp.path(),
            &[event_at(
                5 * CHECKPOINT_US,
                CHECKPOINT_US,
                "BTCUSDT",
                1,
                1,
                90.0,
                1.0,
            )],
        );
        let histories = Arc::new(store.refresh(&config).unwrap());
        let updated = NavTimelineCache::refresh(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            histories.clone(),
            Some(&original),
        )
        .unwrap();
        assert_refreshed_cache_matches_full(&updated, &config, &snapshots, &strategies, &histories);
        assert_eq!(
            updated.dashboard_report().sources[0].symbols[0].venues[0].initial_reference_price,
            Some(90.0)
        );
    }
    #[test]
    fn fifo_refresh_handles_role_corrections_skipped_generations_and_database_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = app_config(vec![source_at("trade01", temp.path(), 0.0005)]);
        config.sources[0].maker_fee_rate = Some(-0.0001);
        let snapshots = Arc::new(BTreeMap::new());
        let strategies = Arc::new(BTreeMap::new());
        let mut store = NavHistoryStore::default();
        let mut previous = NavTimelineCache::build(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            Arc::new(store.refresh(&config).unwrap()),
        )
        .unwrap();
        // An initially absent database becomes populated. Receive keys increase
        // while fill timestamps may be late or exactly on a checkpoint.
        for (index, fill_hour) in [1, 3, 5, 7, 9, 11, 7, 13].into_iter().enumerate() {
            let mut event = strategy_event_at(
                (index as i64 + 1) * CHECKPOINT_US,
                fill_hour * CHECKPOINT_US,
                "BTCUSDT",
                1,
                if index % 3 == 0 { 2 } else { 1 },
                100.0 + index as f64,
                0.3,
                "alpha",
            );
            if index == 4 {
                event.fill_liquidity = Some(crate::model::FillLiquidity::Maker);
            }
            write_events(temp.path(), &[event]);
            let histories = Arc::new(store.refresh(&config).unwrap());
            // Skip publishing a generation, as when a subsequent dashboard
            // preparation step fails after the history scan has succeeded.
            if index == 2 {
                continue;
            }
            let next = NavTimelineCache::refresh(
                config.clone(),
                snapshots.clone(),
                strategies.clone(),
                histories.clone(),
                Some(&previous),
            )
            .unwrap();
            assert_refreshed_cache_matches_full(
                &next,
                &config,
                &snapshots,
                &strategies,
                &histories,
            );
            previous = next;
        }
        // Late raw exchange reports override legacy LIMIT fallback, but never
        // override an explicit uniform fill role. Conflicting reports become
        // Unknown, preserving the existing classification rule.
        for (index, client_hour, maker) in [(0, 4, false), (1, 4, true), (2, 5, false)] {
            {
                let mut options = Options::default();
                options.create_missing_column_families(true);
                let db = DB::open_cf(
                    &options,
                    temp.path(),
                    ["default", UNIFORM_ORDERS_CF, TRADE_UPDATES_CF],
                )
                .unwrap();
                let ts = (20 + index) * CHECKPOINT_US;
                let mut payload = Vec::new();
                for value in [ts, ts, ts] {
                    payload.extend_from_slice(&value.to_le_bytes());
                }
                payload.extend_from_slice(&7_u32.to_le_bytes());
                payload.extend_from_slice(b"BTCUSDT");
                payload.extend_from_slice(&1_i64.to_le_bytes());
                payload.extend_from_slice(&(client_hour * CHECKPOINT_US).to_le_bytes());
                payload.push(1);
                payload.extend_from_slice(&100_f64.to_le_bytes());
                payload.extend_from_slice(&[u8::from(maker), 1]);
                payload.extend_from_slice(&0.3_f64.to_le_bytes());
                payload.push(0);
                db.put_cf(
                    db.cf_handle(TRADE_UPDATES_CF).unwrap(),
                    format!("{ts:020}"),
                    payload,
                )
                .unwrap();
            }
            let histories = Arc::new(store.refresh(&config).unwrap());
            let next = NavTimelineCache::refresh(
                config.clone(),
                snapshots.clone(),
                strategies.clone(),
                histories.clone(),
                Some(&previous),
            )
            .unwrap();
            assert_refreshed_cache_matches_full(
                &next,
                &config,
                &snapshots,
                &strategies,
                &histories,
            );
            assert!(Arc::ptr_eq(
                &previous.sources[&("trade01".into(), false)].checkpoints[0],
                &next.sources[&("trade01".into(), false)].checkpoints[0],
            ));
            previous = next;
        }
        let changed_snapshots = Arc::new(BTreeMap::from([(
            "trade01".into(),
            position_snapshot("trade01", 4 * CHECKPOINT_US, 2.0, Some(90.0)),
        )]));
        let histories = Arc::new(store.refresh(&config).unwrap());
        let next = NavTimelineCache::refresh(
            config.clone(),
            changed_snapshots.clone(),
            strategies.clone(),
            histories.clone(),
            Some(&previous),
        )
        .unwrap();
        assert_refreshed_cache_matches_full(
            &next,
            &config,
            &changed_snapshots,
            &strategies,
            &histories,
        );
        // Replacing the source must not reuse a prior nonempty history even
        // when it happens to contain the same number of refreshes or records.
        DB::destroy(&Options::default(), temp.path()).unwrap();
        write_events(
            temp.path(),
            &[event_at(
                CHECKPOINT_US,
                CHECKPOINT_US,
                "BTCUSDT",
                1,
                1,
                50.0,
                2.0,
            )],
        );
        let histories = Arc::new(store.refresh(&config).unwrap());
        let replacement = NavTimelineCache::refresh(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            histories.clone(),
            Some(&previous),
        )
        .unwrap();
        assert_refreshed_cache_matches_full(
            &replacement,
            &config,
            &snapshots,
            &strategies,
            &histories,
        );
        assert_eq!(
            replacement.dashboard_report().sources[0].order_event_count,
            1
        );
    }
    fn assert_json_same(a: &serde_json::Value, b: &serde_json::Value, path: &str) {
        match (a, b) {
            (serde_json::Value::Object(a), serde_json::Value::Object(b)) => {
                assert_eq!(a.len(), b.len(), "{path}");
                for (k, v) in a {
                    assert_json_same(v, &b[k], &format!("{path}.{k}"));
                }
            }
            (serde_json::Value::Array(a), serde_json::Value::Array(b)) => {
                assert_eq!(a.len(), b.len(), "{path}");
                for (i, (a, b)) in a.iter().zip(b).enumerate() {
                    assert_json_same(a, b, &format!("{path}[{i}]"));
                }
            }
            _ => assert_eq!(a, b, "{path}"),
        }
    }

    #[test]
    fn seven_day_queries_remain_cacheable_after_request_transit() {
        let end = crate::kline::now_us() - 1_000_000;
        let mut key = TimelineCacheKey {
            start: Some(end - daily::RECENT_QUERY_US),
            end,
            sources: vec!["trade01".into()],
            symbols: vec![],
            max_points: 3000,
            tick_interval_us: None,
            strategy_allocation: false,
            minute_marks_revision: None,
            alignment_ends: Vec::new(),
            alignment_marks_revision: None,
        };
        assert!(request_cacheable(&key));
        key.start = Some(end - 30 * crate::funding_daily::DAY_US);
        assert!(!request_cacheable(&key));
    }

    #[test]
    fn daily_fifo_preserves_history_start_without_position_snapshots() {
        let temp = tempfile::tempdir().unwrap();
        let exec = temp.path().join("exec");
        let manager = crate::manager_db::ManagerDb::open(&temp.path().join("manager")).unwrap();
        let daily = Arc::new(daily::DailyFifoStore::open(manager).unwrap());
        let day = crate::funding_daily::DAY_US;
        let start = crate::funding_daily::day_start(1_790_000_000_000_000);
        let now = start + 40 * day;
        let config = app_config(vec![source_at("trade01", &exec, -0.0002)]);
        let events = (0..40)
            .map(|d| {
                strategy_event_at(
                    start + d * day,
                    start + d * day,
                    "BTCUSDT",
                    1,
                    1,
                    100.0 + d as f64,
                    0.7,
                    "alpha",
                )
            })
            .collect::<Vec<_>>();
        write_events(&exec, &events);
        let snapshots = Arc::new(BTreeMap::new());
        let strategies = Arc::new(BTreeMap::new());
        let full = NavTimelineCache::build(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            Arc::new(load_nav_source_histories(&config, &[]).unwrap()),
        )
        .unwrap();
        let recent = NavTimelineCache::refresh_daily(
            config,
            snapshots,
            strategies,
            &BTreeMap::new(),
            &mut NavHistoryStore::default(),
            None,
            daily,
            now,
        )
        .unwrap();
        for allocation in [false, true] {
            for begin in [start, start + 20 * day, start + 39 * day] {
                let request = timeline_request(begin, now, vec!["trade01".into()], vec![]);
                let actual = recent.rebuild(request.clone(), allocation).unwrap();
                let expected = full.rebuild(request, allocation).unwrap();
                assert_eq!(actual.earliest_start_ts_us, start);
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn failed_daily_refresh_does_not_advance_another_sources_cursor() {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        let db = crate::manager_db::ManagerDb::open(&temp.path().join("manager")).unwrap();
        let daily = Arc::new(daily::DailyFifoStore::open(db).unwrap());
        let config = app_config(vec![source_at("a", &a, 0.0), source_at("b", &b, 0.0)]);
        let now = 1_790_000_000_000_000;
        let fill = |t| strategy_event_at(t, t, "BTCUSDT", 1, 1, 100.0, 1.0, "alpha");
        for path in [&a, &b] {
            write_events(path, &[fill(now - 100)]);
        }
        let refresh = |store: &mut NavHistoryStore, previous: Option<&NavTimelineCache>| {
            NavTimelineCache::refresh_daily(
                config.clone(),
                Arc::default(),
                Arc::default(),
                &BTreeMap::new(),
                store,
                previous,
                daily.clone(),
                now,
            )
        };
        let mut store = NavHistoryStore::default();
        let first = refresh(&mut store, None).unwrap();
        let revision = first.histories["a"].revision;
        write_events(&a, &[fill(now - 50)]);
        {
            let db = open_uniform_orders_db(&b);
            db.put_cf(
                db.cf_handle(UNIFORM_ORDERS_CF).unwrap(),
                fill(now - 50).record_key.as_bytes(),
                b"truncated",
            )
            .unwrap();
        }
        assert!(refresh(&mut store, Some(&first)).is_err());
        assert_eq!(store.sources["a"].history.revision, revision);
        write_events(&b, &[fill(now - 50)]);
        write_events(&a, &[fill(now - 10)]);
        let retry = refresh(&mut store, Some(&first)).unwrap();
        assert_eq!(
            retry.histories["a"].checkpoint_epoch,
            first.histories["a"].checkpoint_epoch
        );
        assert_eq!(retry.histories["a"].events.len(), 3);
        assert_eq!(retry.histories["b"].events.len(), 2);
        let full = NavTimelineCache::build(
            config.clone(),
            Arc::default(),
            Arc::default(),
            Arc::new(load_nav_source_histories(&config, &[]).unwrap()),
        )
        .unwrap();
        assert_eq!(retry.dashboard_report(), full.dashboard_report());
    }

    #[test]
    fn daily_fifo_recent_late_fills_reuse_history_and_repair_daily_funding() {
        let temp = tempfile::tempdir().unwrap();
        let exec = temp.path().join("exec");
        let manager = crate::manager_db::ManagerDb::open(&temp.path().join("manager")).unwrap();
        let daily = Arc::new(daily::DailyFifoStore::open(manager).unwrap());
        let day = crate::funding_daily::DAY_US;
        let start = crate::funding_daily::day_start(1_790_000_000_000_000);
        let now = start + 40 * day + 3_600_000_000;
        let config = app_config(vec![source_at("trade01", &exec, -0.0002)]);
        let snapshots = Arc::new(BTreeMap::from([(
            "trade01".into(),
            position_snapshot("trade01", start - 1, 2.0, None),
        )]));
        let events = (0..=40)
            .map(|d| {
                strategy_event_at(
                    start + d * day,
                    start + d * day,
                    "BTCUSDT",
                    1,
                    1,
                    100.0 + d as f64,
                    0.7,
                    "alpha",
                )
            })
            .chain(std::iter::once(strategy_event_at(
                now, now, "BTCUSDT", 1, 2, 151.0, 0.5, "alpha",
            )))
            .collect::<Vec<_>>();
        write_events(&exec, &events);
        let mut store = NavHistoryStore::default();
        let mut cache = NavTimelineCache::refresh_daily(
            config.clone(),
            snapshots.clone(),
            Arc::default(),
            &BTreeMap::new(),
            &mut store,
            None,
            daily.clone(),
            now,
        )
        .unwrap();
        let epoch = cache.histories["trade01"].checkpoint_epoch;
        // Reproduce the 202 ms inversion, then amend a completed recent day.
        // Neither update changes the immutable opening basis or allocations.
        for (receive, fill_ts) in [(now + 1, now - 202_174), (now + 2, start + 38 * day + 500)] {
            let frozen_window =
                timeline_request(start + 39 * day, now, vec!["trade01".into()], vec![]);
            let before_repair = cache.rebuild(frozen_window.clone(), true).unwrap();
            write_events(
                &exec,
                &[strategy_event_at(
                    receive, fill_ts, "BTCUSDT", 1, 2, 149.0, 0.1, "alpha",
                )],
            );
            let updated = NavTimelineCache::refresh_daily(
                config.clone(),
                snapshots.clone(),
                Arc::default(),
                &BTreeMap::new(),
                &mut store,
                Some(&cache),
                daily.clone(),
                now,
            )
            .unwrap();
            // A full scan would reset this provenance epoch. Check the actual
            // cache path as well as the financial results, not just final size.
            assert_eq!(updated.histories["trade01"].checkpoint_epoch, epoch);
            assert_eq!(cache.rebuild(frozen_window, true).unwrap(), before_repair);
            assert!(Arc::ptr_eq(
                &updated.sources[&("trade01".into(), false)],
                &updated.sources[&("trade01".into(), true)]
            ));
            assert!(updated.sources[&("trade01".into(), true)].replayed_fills < events.len());
            let full = NavTimelineCache::build(
                config.clone(),
                snapshots.clone(),
                Arc::default(),
                Arc::new(load_nav_source_histories(&config, &[]).unwrap()),
            )
            .unwrap();
            assert_eq!(updated.dashboard_report(), full.dashboard_report());
            let cutoffs = (1..=40).map(|d| start + d * day - 1).collect::<Vec<_>>();
            assert_eq!(
                updated
                    .funding_daily_fingerprints("trade01", &cutoffs)
                    .unwrap(),
                full.funding_daily_fingerprints("trade01", &cutoffs)
                    .unwrap()
            );
            for allocation in [false, true] {
                let request =
                    timeline_request(start + 37 * day, now, vec!["trade01".into()], vec![]);
                assert_eq!(
                    updated.rebuild(request.clone(), allocation).unwrap(),
                    full.rebuild(request, allocation).unwrap()
                );
            }
            cache = updated;
        }
        // Advancing the day resumes the saved prefix instead of loading all
        // old events merely to extend the cumulative funding input digest.
        let next = NavTimelineCache::refresh_daily(
            config.clone(),
            snapshots.clone(),
            Arc::default(),
            &BTreeMap::new(),
            &mut store,
            Some(&cache),
            daily,
            now + day,
        )
        .unwrap();
        assert_eq!(next.histories["trade01"].checkpoint_epoch, epoch);
        for source in next.sources.values() {
            assert_eq!(source.checkpoints.len(), 1);
            assert_eq!(
                source.checkpoints[0].ts_us,
                checkpoint_start(now + day) - 5 * CHECKPOINT_US
            );
        }
        let full = NavTimelineCache::build(
            config.clone(),
            snapshots,
            Arc::default(),
            Arc::new(load_nav_source_histories(&config, &[]).unwrap()),
        )
        .unwrap();
        let cutoffs = (1..=41).map(|d| start + d * day - 1).collect::<Vec<_>>();
        assert_eq!(
            next.funding_daily_fingerprints("trade01", &cutoffs)
                .unwrap(),
            full.funding_daily_fingerprints("trade01", &cutoffs)
                .unwrap()
        );
    }

    #[test]
    fn bounded_native_rebuild_discards_lifecycle_and_preserves_ownership_and_prices() {
        let temp = tempfile::tempdir().unwrap();
        let exec = temp.path().join("exec");
        let manager_path = temp.path().join("manager");
        let manager = crate::manager_db::ManagerDb::open(&manager_path).unwrap();
        let daily = Arc::new(daily::DailyFifoStore::open(manager).unwrap());
        let day = crate::funding_daily::DAY_US;
        let start = crate::funding_daily::day_start(1_790_000_000_000_000);
        let now = start + 40 * day;
        let mut config = app_config(vec![source_at("trade01", &exec, 0.0005)]);
        config.sources[0].maker_fee_rate = Some(-0.0001);
        let db = open_uniform_orders_db(&exec);
        let cf = db.cf_handle(UNIFORM_ORDERS_CF).unwrap();
        let mut batch = rocksdb::WriteBatch::default();
        let mut expected_recent = 0;
        let mut first_reference = None;
        for d in 0..40_i64 {
            for j in 0..300_i64 {
                let fill_ts = start + d * day + (j + 1) * 1_000;
                let (symbol, venue) = if j / 2 % 2 == 0 {
                    ("BTCUSDT", 1)
                } else {
                    ("BTC", 6)
                };
                for row in 0..4_i64 {
                    // Receive order runs opposite to factual fill order across
                    // the whole history; sorting each receive batch is invalid.
                    let receive = start + (39 - d) * day + (j * 4 + row + 1) * 1_000;
                    let mut event = strategy_event_at(
                        receive,
                        fill_ts,
                        symbol,
                        venue,
                        if j % 2 == 0 { 1 } else { 2 },
                        100.0 + (j % 7) as f64 * 0.000001,
                        if row == 0 { 0.1 } else { 0.0 },
                        "alpha",
                    );
                    event.fill_liquidity = Some(if j % 2 == 0 {
                        crate::model::FillLiquidity::Maker
                    } else {
                        crate::model::FillLiquidity::Taker
                    });
                    if d == 0 && j == 0 && row == 0 {
                        first_reference = Some(event.price);
                    }
                    if row == 0
                        && fill_ts.max(receive)
                            >= crate::funding_daily::day_start(now - daily::FILL_WINDOW_US)
                    {
                        expected_recent += 1;
                    }
                    batch.put_cf(cf, event.record_key.as_bytes(), encode_event(&event));
                    if batch.len() >= 4096 {
                        db.write(std::mem::take(&mut batch)).unwrap();
                    }
                }
            }
        }
        db.write(batch).unwrap();
        drop(db);
        let snapshots = Arc::new(BTreeMap::from([(
            "trade01".into(),
            position_snapshot("trade01", start - 1, 3.0, None),
        )]));
        let strategies = Arc::new(BTreeMap::from([(
            "trade01".into(),
            strategy_position_snapshot(
                "trade01",
                start - 1,
                vec![("alpha", "BTCUSDT", 3.0, first_reference.unwrap())],
            ),
        )]));
        let correction = allocation::AllocationSnapshot {
            source_id: "trade01".into(),
            snapshot_ts_us: start + 15 * day + day / 2,
            positions: vec![
                allocation::AllocationPosition {
                    strategy: "alpha".into(),
                    symbol: "BTCUSDT".into(),
                    venue_code: 1,
                    before_qty: 3.0,
                    after_qty: 0.0,
                    reference_price: 120.0,
                },
                allocation::AllocationPosition {
                    strategy: UNALLOCATED_STRATEGY.into(),
                    symbol: "BTCUSDT".into(),
                    venue_code: 1,
                    before_qty: 0.0,
                    after_qty: 3.0,
                    reference_price: 120.0,
                },
            ],
            restatements: Vec::new(),
        };
        let allocations = Arc::new(vec![correction]);
        let (bounded, state, stats) = daily::rebuild::build(
            config.clone(),
            &config.sources[0],
            snapshots.clone(),
            strategies.clone(),
            allocations.clone(),
            daily,
            now,
        )
        .unwrap();
        assert_eq!(stats.fills, 12_000);
        assert_eq!(stats.zero_fills, 36_000);
        assert_eq!(stats.max_buffered_events, 4096);
        assert!(stats.max_buffered_bytes <= 4 * 1024 * 1024);
        assert_eq!(state.history.events.len(), expected_recent);
        assert!(
            state
                .history
                .events
                .iter()
                .all(|event| event.amount_update > 0.0)
        );
        assert!(state.history.liquidity_by_order.is_empty());
        assert!(state.history.symbol_index_events.len() <= 6);
        let scratch = manager_path.parent().unwrap().join("run/nav-replay");
        assert_eq!(std::fs::read_dir(scratch).unwrap().count(), 0);
        let mut histories = load_nav_source_histories(&config, &[]).unwrap();
        histories.get_mut("trade01").unwrap().allocations = allocations;
        let full =
            NavTimelineCache::build(config.clone(), snapshots, strategies, Arc::new(histories))
                .unwrap();
        assert_eq!(bounded.dashboard_report(), full.dashboard_report());
        assert_eq!(
            bounded.sources[&("trade01".into(), false)]
                .prepared
                .initial_states[&("BTCUSDT".into(), 1)]
                .initial_reference_price,
            first_reference
        );
        let cutoffs = (1..=40).map(|d| start + d * day - 1).collect::<Vec<_>>();
        assert_eq!(
            bounded
                .funding_daily_fingerprints("trade01", &cutoffs)
                .unwrap(),
            full.funding_daily_fingerprints("trade01", &cutoffs)
                .unwrap()
        );
        for mode in [false, true] {
            for begin in [start, start + 20 * day, start + 39 * day] {
                let request = timeline_request(begin, now, vec!["trade01".into()], Vec::new());
                assert_eq!(
                    bounded.rebuild(request.clone(), mode).unwrap(),
                    full.rebuild(request, mode).unwrap()
                );
            }
        }
    }

    #[test]
    #[ignore = "explicit native replay RSS benchmark; creates 1.8 million fixture records"]
    fn native_rebuild_memory_benchmark() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("artifacts/native-rebuild-memory");
        std::fs::create_dir_all(&root).unwrap();
        let temp = tempfile::Builder::new()
            .prefix("fixture-")
            .tempdir_in(&root)
            .unwrap();
        let exec = temp.path().join("exec");
        let mut options = Options::default();
        options.create_if_missing(true);
        options.create_missing_column_families(true);
        options.set_write_buffer_size(8 * 1024 * 1024);
        options.set_max_write_buffer_number(2);
        options.set_max_open_files(64);
        let db = DB::open_cf_descriptors(
            &options,
            &exec,
            [
                ColumnFamilyDescriptor::new("default", options.clone()),
                ColumnFamilyDescriptor::new(UNIFORM_ORDERS_CF, options.clone()),
            ],
        )
        .unwrap();
        let cf = db.cf_handle(UNIFORM_ORDERS_CF).unwrap();
        let day = crate::funding_daily::DAY_US;
        let start = crate::funding_daily::day_start(1_790_000_000_000_000);
        let days = 90_i64;
        let per_day = 5_000_i64;
        let mut batch = rocksdb::WriteBatch::default();
        let mut write = rocksdb::WriteOptions::default();
        write.disable_wal(true);
        for d in 0..days {
            for j in 0..per_day {
                for row in 0..4 {
                    let ts = start + d * day + (j * 4 + row + 1) * 1_000;
                    let mut event = strategy_event_at(
                        ts,
                        ts,
                        "BTCUSDT",
                        1,
                        if j % 2 == 0 { 1 } else { 2 },
                        if j % 2 == 0 { 100.0 } else { 101.0 },
                        if row == 0 { 1.0 } else { 0.0 },
                        "alpha",
                    );
                    event.fill_liquidity = Some(if j % 2 == 0 {
                        crate::model::FillLiquidity::Maker
                    } else {
                        crate::model::FillLiquidity::Taker
                    });
                    batch.put_cf(cf, event.record_key.as_bytes(), encode_event(&event));
                    if batch.len() >= 4096 {
                        db.write_opt(std::mem::take(&mut batch), &write).unwrap();
                    }
                }
            }
        }
        db.write_opt(batch, &write).unwrap();
        drop(db);
        let mut config = app_config(vec![source_at("trade01", &exec, 0.0005)]);
        config.sources[0].maker_fee_rate = Some(-0.0001);
        let mode =
            std::env::var("CTA_NAV_REBUILD_BENCH_MODE").unwrap_or_else(|_| "bounded".to_owned());
        let started = Instant::now();
        let (cache, stats) = if mode == "bounded" {
            let manager = crate::manager_db::ManagerDb::open(&temp.path().join("manager")).unwrap();
            let daily = Arc::new(daily::DailyFifoStore::open(manager).unwrap());
            let (cache, _, stats) = daily::rebuild::build(
                config.clone(),
                &config.sources[0],
                Arc::default(),
                Arc::default(),
                Arc::default(),
                daily,
                start + days * day,
            )
            .unwrap();
            assert_eq!(stats.fills, (days * per_day) as usize);
            assert_eq!(stats.zero_fills, (days * per_day * 3) as usize);
            assert!(stats.max_buffered_events <= 4096);
            (cache, Some(stats))
        } else {
            assert_eq!(mode, "materialized");
            let histories = Arc::new(load_nav_source_histories(&config, &[]).unwrap());
            (
                NavTimelineCache::build(config, Arc::default(), Arc::default(), histories).unwrap(),
                None,
            )
        };
        let elapsed_ms = started.elapsed().as_millis();
        let report = cache.dashboard_report();
        let totals = report.aggregate.totals;
        let pairs = (days * per_day / 2) as u64;
        assert_eq!(totals.fill_count, 2 * pairs);
        assert_eq!(totals.maker_fill_count, pairs);
        assert_eq!(totals.taker_fill_count, pairs);
        assert_close(totals.realized_pnl_before_fee_quote, pairs as f64);
        assert!((totals.estimated_trading_fee_quote - pairs as f64 * 0.0405).abs() < 0.0001);
        let peak_kib = std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find(|line| line.starts_with("VmHWM:"))
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u64>()
            .unwrap();
        println!(
            "BENCH {}",
            serde_json::json!({"mode":mode,"raw_records":days*per_day*4,"fills":totals.fill_count,"elapsed_ms":elapsed_ms,"process_peak_rss_kib":peak_kib,
            "retained_events":cache.histories["trade01"].events.len(),"max_buffered_fills":stats.as_ref().map(|s|s.max_buffered_events),"max_buffered_bytes":stats.as_ref().map(|s|s.max_buffered_bytes),
            "maker_count":totals.maker_fill_count,"taker_count":totals.taker_fill_count,"realized":totals.realized_pnl_before_fee_quote,"fees":totals.estimated_trading_fee_quote})
        );
    }

    #[test]
    fn restart_verifies_old_bytes_and_replays_only_hot_and_new_fills() {
        let temp = tempfile::tempdir().unwrap();
        let exec = temp.path().join("exec");
        let manager = crate::manager_db::ManagerDb::open(&temp.path().join("manager")).unwrap();
        let daily = Arc::new(daily::DailyFifoStore::open(manager.clone()).unwrap());
        let day = crate::funding_daily::DAY_US;
        let start = crate::funding_daily::day_start(1_790_000_000_000_000);
        let now = start + 40 * day;
        let config = app_config(vec![source_at("trade01", &exec, 0.0002)]);
        let make = |receive, ts, side| {
            let mut e = strategy_event_at(
                receive,
                ts,
                "BTCUSDT",
                1,
                side,
                120.0 + (ts - start) as f64 / day as f64,
                0.1,
                "alpha",
            );
            e.fill_liquidity = Some(crate::model::FillLiquidity::Maker);
            e
        };
        let events = (0..40)
            .map(|d| {
                make(
                    start + d * day,
                    start + d * day,
                    if d % 2 == 0 { 1 } else { 2 },
                )
            })
            .collect::<Vec<_>>();
        write_events(&exec, &events);
        let snapshots = Arc::new(BTreeMap::from([(
            "trade01".into(),
            position_snapshot("trade01", start - 1, 2., None),
        )]));
        let strategies = Arc::new(BTreeMap::from([(
            "trade01".into(),
            strategy_position_snapshot("trade01", start - 1, vec![("alpha", "BTCUSDT", 2., 120.)]),
        )]));
        let run = |cfg: &AppConfig, now: i64, expected: Option<i64>| {
            let (actual, state, stats) = daily::rebuild::build(
                cfg.clone(),
                &cfg.sources[0],
                snapshots.clone(),
                strategies.clone(),
                Arc::default(),
                daily.clone(),
                now,
            )
            .unwrap();
            let full = NavTimelineCache::build(
                cfg.clone(),
                snapshots.clone(),
                strategies.clone(),
                Arc::new(load_nav_source_histories(cfg, &[]).unwrap()),
            )
            .unwrap();
            assert_eq!(stats.restored_from, expected);
            if expected.is_some() {
                assert!(stats.fills <= 4, "{}", stats.fills);
            }
            assert_eq!(actual.dashboard_report(), full.dashboard_report());
            assert_eq!(
                state.history.funding_symbols(),
                full.histories["trade01"].funding_symbols()
            );
            let cutoffs = (1..=40).map(|i| start + i * day - 1).collect::<Vec<_>>();
            assert_eq!(
                actual
                    .funding_daily_fingerprints("trade01", &cutoffs)
                    .unwrap(),
                full.funding_daily_fingerprints("trade01", &cutoffs)
                    .unwrap()
            );
            for mode in [false, true] {
                for begin in [start, start + 21 * day, now - 7 * day, now - day] {
                    let request = timeline_request(begin, now, vec!["trade01".into()], vec![]);
                    assert_eq!(
                        actual.rebuild(request.clone(), mode).unwrap(),
                        full.rebuild(request, mode).unwrap()
                    );
                }
            }
        };
        let opening = crate::funding_daily::day_start(now - daily::FILL_WINDOW_US);
        run(&config, now, None);
        run(&config, now, Some(opening));
        write_events(&exec, &[make(now, now - 1, 2)]);
        run(&config, now + day, Some(opening));
        run(&config, now + day, Some(opening + day));
        run(&config, now, None);
        // An old key inserted without a content revision is still detected.
        write_events(&exec, &[make(start + 5, start + 5, 1)]);
        run(&config, now, None);
        write_events(&exec, &[make(now + 1, start + day + 1, 1)]);
        run(&config, now, None);
        let mut fees = config.clone();
        fees.sources[0].estimated_fee_rate = Some(-0.0001);
        run(&fees, now, None);
        run(&fees, now, Some(opening));
        let cf = manager.db().cf_handle(daily::CF).unwrap();
        manager
            .db()
            .put_cf(&cf, b"\0restart-v1\0trade01", b"damaged")
            .unwrap();
        run(&fees, now, None);
        let db = open_uniform_orders_db(&exec);
        db.put(b"uniform_orders_revision", 1u64.to_be_bytes())
            .unwrap();
        drop(db);
        run(&fees, now, None);
    }

    #[test]
    fn restart_keeps_new_reports_but_rebuilds_late_legacy_fees() {
        let temp = tempfile::tempdir().unwrap();
        let exec = temp.path().join("exec");
        let manager = crate::manager_db::ManagerDb::open(&temp.path().join("manager")).unwrap();
        let daily = Arc::new(daily::DailyFifoStore::open(manager).unwrap());
        let day = crate::funding_daily::DAY_US;
        let start = crate::funding_daily::day_start(1_790_000_000_000_000);
        let now = start + 12 * day;
        let mut source = source_at("a", &exec, 0.);
        source.maker_fee_rate = Some(-0.0001);
        source.taker_fee_rate = Some(0.001);
        let config = app_config(vec![source]);
        let fill = |t| strategy_event_at(t, t, "BTCUSDT", 1, 1, 100., 1., "alpha");
        write_events(&exec, &[fill(start), fill(start + 11 * day), fill(now - 1)]);
        let add_report = |ts: i64, client: i64, maker: bool| {
            let mut opts = Options::default();
            opts.create_missing_column_families(true);
            let db = DB::open_cf(
                &opts,
                &exec,
                ["default", UNIFORM_ORDERS_CF, TRADE_UPDATES_CF],
            )
            .unwrap();
            let mut payload = Vec::new();
            for value in [ts, ts, ts] {
                payload.extend(value.to_le_bytes());
            }
            payload.extend(7_u32.to_le_bytes());
            payload.extend(b"BTCUSDT");
            payload.extend(12_i64.to_le_bytes());
            payload.extend(client.to_le_bytes());
            payload.push(1);
            payload.extend(100_f64.to_le_bytes());
            payload.extend([u8::from(maker), 1]);
            payload.extend(1_f64.to_le_bytes());
            payload.push(0);
            db.put_cf(
                db.cf_handle(TRADE_UPDATES_CF).unwrap(),
                format!("{ts:020}"),
                payload,
            )
            .unwrap();
        };
        let run = |at, expected| {
            let (cache, _, stats) = daily::rebuild::build(
                config.clone(),
                &config.sources[0],
                Arc::default(),
                Arc::default(),
                Arc::default(),
                daily.clone(),
                at,
            )
            .unwrap();
            assert_eq!(stats.restored_from, expected);
            let full = NavTimelineCache::build(
                config.clone(),
                Arc::default(),
                Arc::default(),
                Arc::new(load_nav_source_histories(&config, &[]).unwrap()),
            )
            .unwrap();
            assert_eq!(cache.dashboard_report(), full.dashboard_report());
        };
        run(now, None);
        add_report(now + 1, now - 1, false);
        run(now, Some(start + 10 * day));
        add_report(now + 2, start + 11 * day, true);
        run(now + 2 * day, Some(start + 10 * day));
        add_report(now + 3, now + 2, false);
        run(now + 2 * day, Some(start + 12 * day));
        // The prior hot fill has moved behind the new opening.
        add_report(now + 4, start + 11 * day, false);
        run(now + 2 * day, None);
        add_report(now + 5, start, false);
        run(now + 2 * day, None);
    }

    #[test]
    fn agg_trade_history_skips_scan_and_preserves_cutoffs_and_frozen_revision() {
        let temp = tempfile::tempdir().unwrap();
        let exec = temp.path().join("exec");
        let manager = crate::manager_db::ManagerDb::open(&temp.path().join("manager")).unwrap();
        let daily = Arc::new(daily::DailyFifoStore::open(manager).unwrap());
        let day = crate::funding_daily::DAY_US;
        let start = crate::funding_daily::day_start(1_790_000_000_000_000);
        let bucket = crate::agg_trade::BUCKET_US;
        let mut config = app_config(vec![source_at("trade01", &exec, -0.0002)]);
        let events = (0..4)
            .flat_map(|b| {
                (0..60).map(move |i| {
                    let ts = start + b * bucket + i;
                    strategy_event_at(
                        ts,
                        ts,
                        "BTCUSDT",
                        1,
                        if i % 2 == 0 { 1 } else { 2 },
                        100. + i as f64,
                        1.,
                        if i % 4 < 2 { "alpha" } else { "beta" },
                    )
                })
            })
            .chain([strategy_event_at(
                start + 9 * day,
                start + 9 * day,
                "BTCUSDT",
                1,
                1,
                110.,
                1.,
                "alpha",
            )])
            .collect::<Vec<_>>();
        write_events(&exec, &events);
        let mut store = NavHistoryStore::default();
        let mut cache = NavTimelineCache::refresh_daily(
            config.clone(),
            Arc::default(),
            Arc::default(),
            &BTreeMap::new(),
            &mut store,
            None,
            daily,
            start + 10 * day,
        )
        .unwrap();
        let mut request =
            timeline_request(start + 15, start + 9 * day, vec!["trade01".into()], vec![]);
        request.tick_interval_us = Some(bucket);
        let ends = [start + bucket + 29];
        let prices = MinuteMarks::Loaded {
            revision: 0,
            prices: BTreeMap::from([(
                ("BTCUSDT".into(), 1),
                BTreeMap::from([(start + bucket - crate::kline::MINUTE_US, 123.)]),
            )]),
        };
        let run = |c: &NavTimelineCache| {
            c.rebuild_timeline(
                request.clone(),
                true,
                None,
                Some(minute_marks::Alignment {
                    ends: &ends,
                    marks: &prices,
                }),
            )
            .unwrap()
        };
        let raw = run(&cache);
        assert!(raw.aligned_cta_summaries.contains_key(&ends[0]));
        config.dashboard.agg_trade_sources.insert("trade01".into());
        cache.config = config;
        assert_eq!(run(&cache), raw);
        let restored = cache.restore_timeline(&request, true, &ends).unwrap();
        let prepared = &restored.sources[&("trade01".into(), true)].prepared;
        assert_eq!(prepared.fill_events.len(), 1);
        assert_eq!(
            prepared
                .cold_events
                .iter()
                .filter(|e| matches!(e, aggregate::ColdEvent::Closing(..)))
                .count(),
            4
        );
        assert_eq!(run(&cache), raw);
        // Replace the synthetic fixture revision. Hits must still catch up
        // the source and reject an in-place change.
        let db = open_uniform_orders_db(&exec);
        db.put(b"uniform_orders_revision", 1u64.to_be_bytes())
            .unwrap();
        assert!(cache.restore_timeline(&request, true, &ends).is_err());
    }

    #[test]
    fn daily_fifo_retains_seven_days_and_replays_old_windows_exactly() {
        let temp = tempfile::tempdir().unwrap();
        let exec = temp.path().join("exec");
        let manager = crate::manager_db::ManagerDb::open(&temp.path().join("manager")).unwrap();
        let daily = Arc::new(daily::DailyFifoStore::open(manager).unwrap());
        let day = crate::funding_daily::DAY_US;
        let start = crate::funding_daily::day_start(1_790_000_000_000_000);
        let now = start + 40 * day + 123;
        let mut source = source_at("trade01", &exec, -0.0002);
        source.venue = "binance-futures".into();
        let config = app_config(vec![source]);
        let events = (0..40)
            .flat_map(|d| {
                [
                    strategy_event_at(
                        start + d * day,
                        start + d * day,
                        "BTCUSDT",
                        1,
                        1,
                        100.0 + d as f64,
                        0.7,
                        "alpha",
                    ),
                    strategy_event_at(
                        start + d * day + 1,
                        start + d * day + 1,
                        "BTCUSDT",
                        1,
                        2,
                        103.0 + d as f64,
                        0.3,
                        "beta",
                    ),
                    strategy_event_at(
                        start + d * day + 2,
                        start + d * day + 2,
                        "BTC",
                        6,
                        1,
                        104.0 + d as f64,
                        0.1,
                        "alpha",
                    ),
                ]
            })
            .chain((1..=4).map(|slot| {
                let ts = start + 39 * day + slot * CHECKPOINT_US;
                strategy_event_at(ts, ts, "BTCUSDT", 1, 2, 130.0, 0.1, "alpha")
            }))
            .collect::<Vec<_>>();
        write_events(&exec, &events);
        // Receive keys and factual fill timestamps need not fall on the same
        // day; the persisted read cursor must include this earlier receive key.
        write_events(
            &exec,
            &[
                strategy_event_at(
                    start + 19 * day + 3,
                    start + 20 * day + 9,
                    "BTCUSDT",
                    1,
                    2,
                    121.0,
                    0.2,
                    "alpha",
                ),
                strategy_event_at(
                    start + 20 * day - 1,
                    start + 20 * day - 1,
                    "BTCUSDT",
                    1,
                    1,
                    120.0,
                    0.125,
                    "alpha",
                ),
            ],
        );
        let snapshots = Arc::new(BTreeMap::from([(
            "trade01".into(),
            position_snapshot("trade01", start - 1, 2.0, Some(99.0)),
        )]));
        let strategies = Arc::new(BTreeMap::from([(
            "trade01".into(),
            strategy_position_snapshot("trade01", start - 1, vec![("alpha", "BTCUSDT", 2.0, 99.0)]),
        )]));
        let mut store = NavHistoryStore::default();
        let first = NavTimelineCache::refresh_daily(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            &BTreeMap::new(),
            &mut store,
            None,
            daily.clone(),
            now,
        )
        .unwrap();
        assert!(store.sources["trade01"].history.events.len() < events.len() / 4);
        assert!(
            first.sources[&("trade01".into(), false)]
                .prepared
                .fill_events
                .len()
                < events.len() / 4
        );
        // A query spanning the seam includes both endpoints. The hot rows must
        // reference the same frozen events, even when other requests still own them.
        let boundary = first.sources[&("trade01".into(), true)]
            .retained_from_us
            .unwrap();
        let end = boundary + day;
        {
            let _permit = daily::replay_lock();
            let restored = first
                .restore_window(&["trade01".into()], Some(boundary - day), end, true)
                .unwrap();
            let key = ("trade01".into(), true);
            let hot = &first.sources[&key].prepared.fill_events;
            let fills = &restored.sources[&key].prepared.fill_events;
            assert!(fills.front().unwrap().fill_ts_us() < boundary);
            let suffix: Vec<_> = fills
                .iter()
                .filter(|fill| fill.fill_ts_us() >= boundary)
                .collect();
            let expected: Vec<_> = hot
                .iter()
                .take_while(|fill| fill.fill_ts_us() <= end)
                .collect();
            assert_eq!(suffix.len(), expected.len());
            assert_eq!(suffix.first().unwrap().fill_ts_us(), boundary);
            assert_eq!(suffix.last().unwrap().fill_ts_us(), end);
            assert!(
                suffix
                    .iter()
                    .zip(expected)
                    .all(|(a, b)| Arc::ptr_eq(&a.event, &b.event))
            );
        }
        // Cost analysis reads the same rows across that seam, without needing
        // the complete account history. Compare with an unbounded scan.
        let everything = load_nav_source_histories(&config, &[]).unwrap();
        for begin in [
            boundary - 6 * day - 5,
            boundary - day,
            boundary - 1,
            boundary,
            boundary + 7,
        ] {
            let rows = |history: &NavSourceHistory| {
                history
                    .events
                    .iter()
                    .filter(|e| {
                        e.amount_update > 0.0 && e.event_ts_us >= begin && e.update_ts_us >= begin
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            };
            let selected = first.fills_since(&config.sources[0], begin).unwrap();
            let expected = rows(&everything["trade01"]);
            assert!(!expected.is_empty());
            assert_eq!(rows(&selected), expected);
            if begin < boundary {
                assert_eq!(selected.events.len(), expected.len());
            }
        }
        let verify = |cache: &NavTimelineCache, cfg: &AppConfig| {
            let slots = [5, 2, 1, 0].map(|n| checkpoint_start(now) - n * CHECKPOINT_US);
            let one_day_start = now - day - 2 * crate::kline::MINUTE_US;
            let ids = vec!["trade01".to_owned()];
            assert!(!cache.needs_history(&ids, Some(one_day_start)));
            assert!(cache.needs_history(&ids, Some(slots[0] - 1)));
            for view in cache.sources.values() {
                assert_eq!(
                    view.checkpoints
                        .iter()
                        .map(|cp| cp.ts_us)
                        .collect::<Vec<_>>(),
                    slots
                );
            }
            let full = NavTimelineCache::build(
                cfg.clone(),
                snapshots.clone(),
                strategies.clone(),
                Arc::new(load_nav_source_histories(cfg, &[]).unwrap()),
            )
            .unwrap();
            assert_eq!(cache.dashboard_report(), full.dashboard_report());
            for allocation in [false, true] {
                for begin in [
                    start,
                    start + 2 * day,
                    start + 20 * day + 13,
                    start + 33 * day,
                    start + 39 * day,
                    now - 30 * day,
                    now - 7 * day,
                    one_day_start,
                    now - day,
                    slots[0] - 1,
                    slots[0],
                    slots[0] + 1,
                ] {
                    let request = timeline_request(begin, now, vec!["trade01".into()], vec![]);
                    let actual = cache.rebuild(request.clone(), allocation).unwrap();
                    let expected = full.rebuild(request, allocation).unwrap();
                    assert_json_same(
                        &serde_json::to_value(actual.as_ref()).unwrap(),
                        &serde_json::to_value(expected.as_ref()).unwrap(),
                        &format!("start={begin} allocation={allocation}"),
                    );
                }
            }
            let report = full
                .rebuild(
                    timeline_request(start, now, vec!["trade01".into()], vec![]),
                    true,
                )
                .unwrap();
            let rates = BTreeMap::from([(
                "BTCUSDT".to_owned(),
                Arc::new(
                    (1..40)
                        .map(|d| crate::funding_rates::FundingRate {
                            venue_code: 1,
                            symbol: "BTCUSDT".into(),
                            ts_us: start + d * day,
                            rate: 0.0001,
                            mark_price: Some(120.0),
                            rate_type: "Regular".into(),
                        })
                        .collect::<Vec<_>>(),
                ),
            )]);
            let actual_funding = cache
                .estimate_funding_records(&report, true, &rates)
                .unwrap();
            let expected_funding = full
                .estimate_funding_records(&report, true, &rates)
                .unwrap();
            assert_eq!(
                actual_funding.skipped_settlements,
                expected_funding.skipped_settlements
            );
            assert_eq!(
                actual_funding.skipped_by_symbol,
                expected_funding.skipped_by_symbol
            );
            assert_eq!(
                serde_json::to_value(actual_funding.records).unwrap(),
                serde_json::to_value(expected_funding.records).unwrap()
            );
            // A settlement exactly at the report end still counts nearby
            // post-settlement fills for diagnostics, without charging them.
            let mut endpoint = report.as_ref().clone();
            endpoint.start_ts_us = start + 20 * day;
            endpoint.end_ts_us = endpoint.start_ts_us;
            let frozen = cache
                .estimate_funding_records(&endpoint, true, &rates)
                .unwrap();
            let reference = full
                .estimate_funding_records(&endpoint, true, &rates)
                .unwrap();
            assert_eq!(reference.records.len(), 1);
            assert_eq!(reference.records[0].boundary_fill_count, 4);
            assert_eq!(
                serde_json::to_value(frozen.records).unwrap(),
                serde_json::to_value(reference.records).unwrap()
            );
            let export = StrategyPnlRequest {
                source_id: "trade01".into(),
                strategy_name: "alpha".into(),
                start_ts_us: start + 2 * day,
                end_ts_us: now,
            };
            assert_eq!(
                cache.rebuild_strategy_pnl(export.clone()).unwrap(),
                full.rebuild_strategy_pnl(export).unwrap()
            );
            assert_eq!(
                cache.histories["trade01"].funding_symbols(),
                full.histories["trade01"].funding_symbols()
            );
            let cutoffs = [start + 3 * day - 1, start + 20 * day - 1, now];
            assert_eq!(
                cache
                    .funding_daily_fingerprints("trade01", &cutoffs)
                    .unwrap(),
                full.funding_daily_fingerprints("trade01", &cutoffs)
                    .unwrap()
            );
        };
        verify(&first, &config);
        // A fresh delta uses the existing boundary and does not reload old events.
        write_events(
            &exec,
            &[strategy_event_at(
                now - 1,
                now - 1,
                "BTCUSDT",
                1,
                2,
                150.0,
                0.9,
                "alpha",
            )],
        );
        let second = NavTimelineCache::refresh_daily(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            &BTreeMap::new(),
            &mut store,
            Some(&first),
            daily.clone(),
            now,
        )
        .unwrap();
        verify(&second, &config);
        // Old event timestamp, new receive key: invalidate the affected chain.
        write_events(
            &exec,
            &[strategy_event_at(
                now + 1,
                start + 3 * day + 5,
                "BTCUSDT",
                1,
                2,
                111.0,
                0.1,
                "alpha",
            )],
        );
        let third = NavTimelineCache::refresh_daily(
            config.clone(),
            snapshots.clone(),
            strategies.clone(),
            &BTreeMap::new(),
            &mut store,
            Some(&second),
            daily.clone(),
            now,
        )
        .unwrap();
        verify(&third, &config);
        // Fee changes cannot reuse yesterday's fee-dependent FIFO state.
        let mut fees = config.clone();
        fees.sources[0].estimated_fee_rate = Some(0.002);
        let fourth = NavTimelineCache::refresh_daily(
            fees.clone(),
            snapshots.clone(),
            strategies.clone(),
            &BTreeMap::new(),
            &mut store,
            Some(&third),
            daily.clone(),
            now,
        )
        .unwrap();
        verify(&fourth, &fees);
        // Restart reconstructs provenance before trusting existing disk checkpoints.
        let restarted = NavTimelineCache::refresh_daily(
            fees.clone(),
            snapshots,
            strategies,
            &BTreeMap::new(),
            &mut NavHistoryStore::default(),
            None,
            daily,
            now,
        )
        .unwrap();
        assert_eq!(fourth.dashboard_report(), restarted.dashboard_report());
    }
}

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use sqlx::postgres::PgPool;

use crate::config::{FeeRates, QuoteFeeRates, validate_fee_rates};
use crate::order_config::{
    ExecutionAlgorithm, OrderParameters, TargetPosition, validate_strategy_name,
};

pub const DEFAULT_CONTRACT_LEVERAGE: i32 = 5;
pub const MIN_CONTRACT_LEVERAGE: i32 = 1;
pub const MAX_CONTRACT_LEVERAGE: i32 = 125;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PositionStrategy {
    pub strategy_name: String,
    pub targets: BTreeMap<String, TargetPosition>,
    #[serde(default)]
    pub symbol_order_strategy_overrides: BTreeMap<String, String>,
    /// Publication-scoped duration: futures targets run Paced TWAP over this
    /// many minutes. None follows the bound order templates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paced_twap_minutes: Option<i32>,
    pub updated_at_us: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrderStrategy {
    pub strategy_name: String,
    pub order_parameters: OrderParameters,
    pub updated_at_us: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountBinding {
    pub source_id: String,
    pub binding_name: String,
    pub position_strategy_name: String,
    pub order_strategy_name: String,
    pub shares: f64,
    pub updated_at_us: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountStudio {
    pub source_id: String,
    /// NAV estimated trading fee rate as a fraction (e.g. 0.0004 = 4 bps).
    pub estimated_fee_rate: f64,
    pub maker_fee_rate: f64,
    pub taker_fee_rate: f64,
    /// Fee rate frozen onto newly staged theoretical TWAP executions.
    pub theoretical_twap_fee_rate: f64,
    pub quote_fee_rates: BTreeMap<String, QuoteFeeRates>,
    pub bindings: Vec<AccountBinding>,
    pub configuration: crate::virtual_accounts::AccountConfiguration,
    pub pending_publishes: Vec<crate::virtual_accounts::PendingPublish>,
}

#[derive(Debug, Deserialize)]
pub struct SaveEstimatedFeeRateRequest {
    pub estimated_fee_rate: f64,
}

#[derive(Debug, Deserialize)]
pub struct SaveFeeRatesRequest {
    pub maker_fee_rate: f64,
    pub taker_fee_rate: f64,
    #[serde(default)]
    pub theoretical_twap_fee_rate: Option<f64>,
    #[serde(default)]
    pub quote_fee_rates: Option<BTreeMap<String, QuoteFeeRates>>,
}

#[derive(Debug, Deserialize)]
pub struct SavePositionStrategyRequest {
    pub strategy_name: String,
    #[serde(default)]
    pub targets: BTreeMap<String, TargetPosition>,
    #[serde(default)]
    pub symbol_order_strategy_overrides: BTreeMap<String, String>,
    #[serde(default)]
    pub paced_twap_minutes: Option<i32>,
}

impl SavePositionStrategyRequest {
    pub fn normalize_symbols(&mut self) -> Result<(), String> {
        self.targets = crate::market_data::normalize_targets(std::mem::take(&mut self.targets))?;
        self.symbol_order_strategy_overrides = crate::market_data::normalize_targets(
            std::mem::take(&mut self.symbol_order_strategy_overrides),
        )?;
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
pub struct SaveOrderStrategyRequest {
    pub strategy_name: String,
    pub order_parameters: OrderParameters,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct OrderTemplateAccess<'a>(Option<&'a [String]>);

impl<'a> OrderTemplateAccess<'a> {
    pub fn for_user(config: &'a crate::config::AppConfig, username: &str) -> Self {
        Self(
            config
                .dashboard
                .order_strategy_allowlists
                .get(&username.to_ascii_lowercase())
                .map(Vec::as_slice),
        )
    }

    pub fn allows(self, name: &str) -> bool {
        self.0
            .is_none_or(|names| names.iter().any(|allowed| allowed == name))
    }

    pub fn filter_overrides(self, overrides: &mut BTreeMap<String, String>) {
        if self.0.is_some() {
            overrides.retain(|_, name| self.allows(name));
        }
    }

    pub fn account_studio(self, mut studio: AccountStudio) -> AccountStudio {
        for binding in &mut studio.bindings {
            if !self.allows(&binding.order_strategy_name) {
                binding.order_strategy_name.clear();
            }
        }
        studio
    }

    pub fn allows_virtual(self, account: &crate::virtual_accounts::VirtualAccount) -> bool {
        account
            .bindings
            .iter()
            .chain(&account.expanded_bindings)
            .all(|binding| self.allows(&binding.order_strategy_name))
    }
}

#[derive(Debug, Deserialize)]
pub struct SaveSymbolContractLeverageRequest {
    pub symbol: String,
    pub contract_leverage: i32,
}

#[derive(Debug, Deserialize)]
pub struct SaveBindingRequest {
    pub binding_name: String,
    pub position_strategy_name: String,
    pub order_strategy_name: String,
    #[serde(default = "default_shares")]
    pub shares: f64,
}

#[derive(Debug, Deserialize)]
pub struct SaveBindingSharesRequest {
    pub shares: f64,
}

fn default_shares() -> f64 {
    1.0
}

pub fn scale_targets(
    targets: &BTreeMap<String, TargetPosition>,
    shares: f64,
) -> BTreeMap<String, TargetPosition> {
    targets
        .iter()
        .map(|(symbol, target)| {
            (
                symbol.clone(),
                TargetPosition {
                    clear: target.clear,
                    qty: if shares == 0.0 {
                        0.0
                    } else {
                        target.qty * shares
                    },
                    signal: target.signal,
                },
            )
        })
        .collect()
}

pub fn validate_targets(targets: &BTreeMap<String, TargetPosition>) -> Result<(), String> {
    let cross = targets.keys().any(|s| s.contains(':'));
    for (symbol, target) in targets {
        crate::market_data::validate_target(symbol)?;
        if cross {
            let Some((venue, asset)) = symbol.split_once(':') else {
                return Err("cross spread requires venue-qualified targets for both legs".into());
            };
            let other = if venue == "okex-futures" {
                "binance-futures"
            } else {
                "okex-futures"
            };
            if !targets.contains_key(&format!("{other}:{asset}")) {
                return Err(format!("cross spread is missing {other}:{asset}"));
            }
        }
        if target.clear && target.qty != 0.0 {
            return Err(format!("targets.{symbol}: clear requires zero quantity"));
        }
        if !target.qty.is_finite() {
            return Err(format!("targets.{symbol}.qty must be finite"));
        }
        crate::order_config::validate_target_signal(target.signal)
            .map_err(|error| format!("targets.{symbol}.{error}"))?;
    }
    Ok(())
}

pub fn validate_symbol_order_strategy_overrides(
    targets: &BTreeMap<String, TargetPosition>,
    overrides: &BTreeMap<String, String>,
) -> Result<(), String> {
    for (symbol, order_strategy_name) in overrides {
        crate::market_data::validate_target(symbol)?;
        if !targets.contains_key(symbol) {
            return Err(format!(
                "symbol_order_strategy_overrides.{symbol} has no matching target"
            ));
        }
        validate_strategy_name(order_strategy_name)
            .map_err(|error| format!("symbol_order_strategy_overrides.{symbol}.{error}"))?;
    }
    Ok(())
}

pub const MAX_DYNAMIC_PACED_TWAP_MINUTES: i32 = 60;

pub fn validate_paced_twap_minutes(minutes: Option<i32>) -> Result<(), String> {
    if minutes.is_some_and(|m| !(1..=MAX_DYNAMIC_PACED_TWAP_MINUTES).contains(&m)) {
        return Err(format!(
            "paced_twap_minutes must be an integer from 1 to {MAX_DYNAMIC_PACED_TWAP_MINUTES}"
        ));
    }
    Ok(())
}

pub fn validate_nonnegative_multiplier(value: f64, field: &str) -> Result<(), String> {
    if !value.is_finite() || value < 0.0 {
        return Err(format!("{field} must be finite and non-negative"));
    }
    Ok(())
}

pub fn validate_contract_leverage(value: i32) -> Result<(), String> {
    if !(MIN_CONTRACT_LEVERAGE..=MAX_CONTRACT_LEVERAGE).contains(&value) {
        return Err(format!(
            "contract_leverage must be an integer from {MIN_CONTRACT_LEVERAGE} to {MAX_CONTRACT_LEVERAGE}"
        ));
    }
    Ok(())
}

pub fn validate_estimated_fee_rate(value: f64) -> Result<(), String> {
    if !value.is_finite() {
        return Err("estimated_fee_rate must be finite".to_string());
    }
    Ok(())
}

pub fn validate_account_fee_rates(maker: f64, taker: f64) -> Result<(), String> {
    validate_fee_rates(&FeeRates {
        maker,
        taker,
        by_quote: Default::default(),
    })
    .map_err(|error| error.to_string())
}

pub fn validate_theoretical_twap_fee_rate(value: f64) -> Result<(), String> {
    if !value.is_finite() {
        return Err("theoretical_twap_fee_rate must be finite".to_string());
    }
    Ok(())
}

pub fn resolve_theoretical_twap_fee_rate(
    maker: f64,
    taker: f64,
    configured: Option<f64>,
) -> Result<f64, String> {
    validate_account_fee_rates(maker, taker)?;
    let fee_rate = configured.unwrap_or(maker * 0.5 + taker * 0.5);
    validate_theoretical_twap_fee_rate(fee_rate)?;
    Ok(fee_rate)
}

pub fn validate_contract_symbol(symbol: &str) -> Result<(), String> {
    if symbol != symbol.trim().to_uppercase() {
        return Err(format!("invalid symbol: {symbol}"));
    }
    crate::order_config::normalize_exec_symbol(symbol).map(|_| ())
}

impl PositionStrategy {
    pub fn validate(&self) -> Result<(), String> {
        validate_strategy_name(&self.strategy_name)?;
        validate_targets(&self.targets)?;
        validate_paced_twap_minutes(self.paced_twap_minutes)?;
        validate_symbol_order_strategy_overrides(
            &self.targets,
            &self.symbol_order_strategy_overrides,
        )?;
        Ok(())
    }
}

impl AccountStudio {
    pub fn from_parts(
        source_id: String,
        fee_rates: FeeRates,
        theoretical_twap_fee_rate: f64,
        bindings: Vec<AccountBinding>,
    ) -> Self {
        Self {
            source_id,
            estimated_fee_rate: fee_rates.taker,
            maker_fee_rate: fee_rates.maker,
            taker_fee_rate: fee_rates.taker,
            theoretical_twap_fee_rate,
            quote_fee_rates: fee_rates.by_quote,
            bindings,
            configuration: Default::default(),
            pending_publishes: Vec::new(),
        }
    }
}

pub async fn list_active_binding_source_ids_for_position(
    pool: &PgPool,
    strategy_name: &str,
) -> Result<Vec<String>> {
    let bindings = list_active_bindings_for_position(pool, strategy_name).await?;
    let mut source_ids = bindings
        .into_iter()
        .map(|binding| binding.source_id)
        .collect::<Vec<_>>();
    source_ids.sort();
    source_ids.dedup();
    Ok(source_ids)
}

#[derive(Debug, Clone, PartialEq)]
pub struct BindingPublishSnapshot {
    pub source_id: String,
    pub binding_name: String,
    pub shares: f64,
}

pub async fn list_publish_snapshots_for_position(
    pool: &PgPool,
    strategy_name: &str,
) -> Result<Vec<BindingPublishSnapshot>> {
    let rows = sqlx::query(
        r#"
        SELECT
            b.source_id,
            b.binding_name,
            b.shares
        FROM cta_account_strategy_bindings b
        WHERE b.position_strategy_name = $1
          AND b.shares > 0
        ORDER BY b.source_id, b.binding_name
        "#,
    )
    .bind(strategy_name)
    .fetch_all(pool)
    .await
    .with_context(|| {
        format!("failed to list publish snapshots for position strategy {strategy_name}")
    })?;
    rows.into_iter()
        .map(|row| {
            Ok(BindingPublishSnapshot {
                source_id: row.try_get("source_id")?,
                binding_name: row.try_get("binding_name")?,
                shares: row.try_get("shares")?,
            })
        })
        .collect()
}

pub async fn list_active_bindings_for_position(
    pool: &PgPool,
    strategy_name: &str,
) -> Result<Vec<AccountBinding>> {
    Ok(list_bindings_for_position(pool, strategy_name)
        .await?
        .into_iter()
        .filter(|binding| binding.shares > 0.0)
        .collect())
}

pub(crate) async fn list_bindings_for_position(
    pool: &PgPool,
    strategy_name: &str,
) -> Result<Vec<AccountBinding>> {
    let rows = sqlx::query(
        r#"
        SELECT
            b.source_id,
            b.binding_name,
            b.position_strategy_name,
            b.order_strategy_name,
            b.shares,
            b.updated_at_us
        FROM cta_account_strategy_bindings b
        WHERE b.position_strategy_name = $1
        ORDER BY b.source_id, b.binding_name
        "#,
    )
    .bind(strategy_name)
    .fetch_all(pool)
    .await
    .with_context(|| format!("failed to list bindings for position strategy {strategy_name}"))?;
    rows.into_iter()
        .map(|row| {
            Ok(AccountBinding {
                source_id: row.try_get("source_id")?,
                binding_name: row.try_get("binding_name")?,
                position_strategy_name: row.try_get("position_strategy_name")?,
                order_strategy_name: row.try_get("order_strategy_name")?,
                shares: row.try_get("shares")?,
                updated_at_us: row.try_get("updated_at_us")?,
            })
        })
        .collect()
}

pub async fn list_position_strategies(pool: &PgPool) -> Result<Vec<PositionStrategy>> {
    let rows = sqlx::query(
        r#"
        SELECT strategy_name, targets, symbol_order_strategy_overrides, paced_twap_minutes, updated_at_us
        FROM cta_position_strategies
        ORDER BY strategy_name
        "#,
    )
    .fetch_all(pool)
    .await
    .context("failed to list position strategies")?;
    rows.into_iter().map(decode_position_row).collect()
}

/// Access control state for one position strategy's publish endpoint.
#[derive(Debug, Clone)]
pub struct PositionAccess {
    /// Session user who first created the strategy; NULL for machine-created
    /// or pre-existing strategies.
    pub created_by_user_id: Option<i64>,
    /// SHA-256 hex of the publish token. NULL/empty keeps legacy open pushes.
    pub publish_token_hash: Option<String>,
    /// When false the strategy is private: only admins, the creator, granted
    /// users, and publish managers can see it. New strategies default to
    /// private.
    pub open_visibility: bool,
    pub manager_user_ids: Vec<i64>,
    /// Per-user grants: "view" or "configure" (configure implies view).
    pub grants: BTreeMap<i64, String>,
}

impl PositionAccess {
    pub fn token_required(&self) -> bool {
        self.publish_token_hash
            .as_deref()
            .is_some_and(|hash| !hash.is_empty())
    }

    pub fn user_can_publish(&self, user_id: i64) -> bool {
        self.created_by_user_id == Some(user_id) || self.manager_user_ids.contains(&user_id)
    }

    /// Grants are a separate axis from publish managers. A strategy is
    /// visible to every logged-in user only while `open_visibility` is set;
    /// otherwise only the creator, granted users, and managers can see it
    /// (admins always see all).
    pub fn user_can_view(&self, user_id: i64) -> bool {
        self.open_visibility
            || self.created_by_user_id == Some(user_id)
            || self.grants.contains_key(&user_id)
            || self.manager_user_ids.contains(&user_id)
    }

    /// Configure authorizes binding this strategy to an account and editing
    /// its targets. Creators and managers hold it implicitly. Binding still
    /// requires the destination account's separate configure permission.
    pub fn user_can_configure(&self, user_id: i64) -> bool {
        self.created_by_user_id == Some(user_id)
            || self.manager_user_ids.contains(&user_id)
            || self
                .grants
                .get(&user_id)
                .is_some_and(|level| level == "configure")
    }

    /// Configure holders also manage this strategy's view/configure grants,
    /// which is how a strategy owner delegates access to other users.
    pub fn user_can_manage_grants(&self, user_id: i64) -> bool {
        self.user_can_configure(user_id)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PositionManagerView {
    pub user_id: i64,
    pub username: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PositionGrantView {
    pub user_id: i64,
    pub username: String,
    pub access_level: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PositionAccessView {
    pub strategy_name: String,
    pub created_by: Option<String>,
    pub publish_token_set: bool,
    /// True means every logged-in user can see the strategy. False keeps it
    /// private to admins, the creator, granted users, and managers.
    pub open_visibility: bool,
    pub managers: Vec<PositionManagerView>,
    pub grants: Vec<PositionGrantView>,
}

#[derive(Debug, Deserialize)]
pub struct SavePositionPublishTokenRequest {
    pub publish_token: String,
}

#[derive(Debug, Deserialize)]
pub struct SavePositionManagersRequest {
    pub user_ids: Vec<i64>,
}

#[derive(Debug, Deserialize)]
pub struct PositionGrantInput {
    pub user_id: i64,
    pub access_level: String,
}

#[derive(Debug, Deserialize)]
pub struct SavePositionGrantsRequest {
    pub grants: Vec<PositionGrantInput>,
    pub open_visibility: bool,
}

pub fn validate_publish_token(token: &str) -> Result<(), String> {
    if !(8..=128).contains(&token.len()) {
        return Err("publish_token must contain between 8 and 128 characters".to_string());
    }
    Ok(())
}

pub async fn load_position_access(
    pool: &PgPool,
    strategy_name: &str,
) -> Result<Option<PositionAccess>> {
    let row = sqlx::query(
        "SELECT created_by_user_id, publish_token_hash, open_visibility FROM cta_position_strategies WHERE strategy_name = $1",
    )
    .bind(strategy_name)
    .fetch_optional(pool)
    .await
    .context("failed to load position strategy access")?;
    let Some(row) = row else {
        return Ok(None);
    };
    let manager_user_ids = sqlx::query_scalar::<_, i64>(
        "SELECT user_id FROM cta_position_strategy_managers WHERE strategy_name = $1",
    )
    .bind(strategy_name)
    .fetch_all(pool)
    .await
    .context("failed to load position strategy managers")?;
    let grant_rows = sqlx::query(
        "SELECT user_id, access_level FROM cta_position_strategy_grants WHERE strategy_name = $1",
    )
    .bind(strategy_name)
    .fetch_all(pool)
    .await
    .context("failed to load position strategy grants")?;
    let mut grants = BTreeMap::new();
    for grant_row in grant_rows {
        grants.insert(
            grant_row.try_get::<i64, _>("user_id")?,
            grant_row.try_get::<String, _>("access_level")?,
        );
    }
    Ok(Some(PositionAccess {
        created_by_user_id: row.try_get("created_by_user_id")?,
        publish_token_hash: row.try_get("publish_token_hash")?,
        open_visibility: row.try_get("open_visibility")?,
        manager_user_ids,
        grants,
    }))
}

/// Per-strategy visibility used to filter the catalog list for non-admin
/// users. Mirrors PositionAccess but without the publish token hash.
#[derive(Debug, Clone)]
pub struct PositionVisibility {
    pub strategy_name: String,
    pub created_by_user_id: Option<i64>,
    pub open_visibility: bool,
    pub manager_user_ids: Vec<i64>,
    /// Per-user grants: "view" or "configure" (configure implies view).
    pub grants: BTreeMap<i64, String>,
}

impl PositionVisibility {
    pub fn user_can_view(&self, user_id: i64) -> bool {
        self.open_visibility
            || self.created_by_user_id == Some(user_id)
            || self.grants.contains_key(&user_id)
            || self.manager_user_ids.contains(&user_id)
    }

    pub fn user_can_configure(&self, user_id: i64) -> bool {
        self.created_by_user_id == Some(user_id)
            || self.manager_user_ids.contains(&user_id)
            || self
                .grants
                .get(&user_id)
                .is_some_and(|level| level == "configure")
    }
}

pub async fn list_position_visibility(pool: &PgPool) -> Result<Vec<PositionVisibility>> {
    let rows = sqlx::query(
        r#"
        SELECT p.strategy_name, p.created_by_user_id, p.open_visibility,
            COALESCE((SELECT array_agg(m.user_id) FROM cta_position_strategy_managers m
                      WHERE m.strategy_name = p.strategy_name), '{}') AS manager_user_ids
        FROM cta_position_strategies p
        "#,
    )
    .fetch_all(pool)
    .await
    .context("failed to list position strategy visibility")?;
    let grant_rows = sqlx::query(
        "SELECT strategy_name, user_id, access_level FROM cta_position_strategy_grants",
    )
    .fetch_all(pool)
    .await
    .context("failed to list position strategy grants")?;
    let mut grants_by_strategy: std::collections::HashMap<String, BTreeMap<i64, String>> =
        std::collections::HashMap::new();
    for row in grant_rows {
        grants_by_strategy
            .entry(row.try_get("strategy_name")?)
            .or_default()
            .insert(row.try_get("user_id")?, row.try_get("access_level")?);
    }
    rows.into_iter()
        .map(|row| {
            let strategy_name: String = row.try_get("strategy_name")?;
            Ok(PositionVisibility {
                grants: grants_by_strategy
                    .remove(&strategy_name)
                    .unwrap_or_default(),
                strategy_name,
                created_by_user_id: row.try_get("created_by_user_id")?,
                open_visibility: row.try_get("open_visibility")?,
                manager_user_ids: row.try_get("manager_user_ids")?,
            })
        })
        .collect()
}

pub async fn list_position_access(pool: &PgPool) -> Result<Vec<PositionAccessView>> {
    let rows = sqlx::query(
        r#"
        SELECT p.strategy_name, u.username AS created_by, p.publish_token_hash, p.open_visibility
        FROM cta_position_strategies p
        LEFT JOIN cta_users u ON u.user_id = p.created_by_user_id
        ORDER BY p.strategy_name
        "#,
    )
    .fetch_all(pool)
    .await
    .context("failed to list position strategy access")?;
    let manager_rows = sqlx::query(
        r#"
        SELECT m.strategy_name, m.user_id, u.username
        FROM cta_position_strategy_managers m
        JOIN cta_users u ON u.user_id = m.user_id
        WHERE u.disabled = false
        ORDER BY u.username
        "#,
    )
    .fetch_all(pool)
    .await
    .context("failed to list position strategy managers")?;
    let grant_rows = sqlx::query(
        r#"
        SELECT g.strategy_name, g.user_id, u.username, g.access_level
        FROM cta_position_strategy_grants g
        JOIN cta_users u ON u.user_id = g.user_id
        WHERE u.disabled = false
        ORDER BY u.username
        "#,
    )
    .fetch_all(pool)
    .await
    .context("failed to list position strategy grants")?;
    let mut managers_by_strategy: std::collections::HashMap<String, Vec<PositionManagerView>> =
        std::collections::HashMap::new();
    for row in manager_rows {
        managers_by_strategy
            .entry(row.try_get("strategy_name")?)
            .or_default()
            .push(PositionManagerView {
                user_id: row.try_get("user_id")?,
                username: row.try_get("username")?,
            });
    }
    let mut grants_by_strategy: std::collections::HashMap<String, Vec<PositionGrantView>> =
        std::collections::HashMap::new();
    for row in grant_rows {
        grants_by_strategy
            .entry(row.try_get("strategy_name")?)
            .or_default()
            .push(PositionGrantView {
                user_id: row.try_get("user_id")?,
                username: row.try_get("username")?,
                access_level: row.try_get("access_level")?,
            });
    }
    rows.into_iter()
        .map(|row| {
            let strategy_name: String = row.try_get("strategy_name")?;
            Ok(PositionAccessView {
                publish_token_set: row
                    .try_get::<Option<String>, _>("publish_token_hash")?
                    .is_some_and(|hash| !hash.is_empty()),
                open_visibility: row.try_get("open_visibility")?,
                managers: managers_by_strategy
                    .remove(&strategy_name)
                    .unwrap_or_default(),
                grants: grants_by_strategy
                    .remove(&strategy_name)
                    .unwrap_or_default(),
                strategy_name,
                created_by: row.try_get("created_by")?,
            })
        })
        .collect()
}

pub async fn position_access_view(
    pool: &PgPool,
    strategy_name: &str,
) -> Result<Option<PositionAccessView>> {
    Ok(list_position_access(pool)
        .await?
        .into_iter()
        .find(|view| view.strategy_name == strategy_name))
}

pub async fn set_position_publish_token(
    pool: &PgPool,
    strategy_name: &str,
    publish_token_hash: Option<String>,
) -> Result<bool> {
    let result = sqlx::query(
        "UPDATE cta_position_strategies SET publish_token_hash = $2 WHERE strategy_name = $1",
    )
    .bind(strategy_name)
    .bind(publish_token_hash)
    .execute(pool)
    .await
    .with_context(|| format!("failed to save publish token for {strategy_name}"))?;
    Ok(result.rows_affected() > 0)
}

pub async fn set_position_managers(
    pool: &PgPool,
    strategy_name: &str,
    user_ids: &[i64],
) -> Result<bool> {
    let unique = user_ids.iter().copied().collect::<BTreeSet<_>>();
    let mut tx = pool
        .begin()
        .await
        .context("failed to begin manager update")?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM cta_position_strategies WHERE strategy_name = $1)",
    )
    .bind(strategy_name)
    .fetch_one(&mut *tx)
    .await
    .context("failed to load position strategy")?;
    if !exists {
        return Ok(false);
    }
    for user_id in &unique {
        let valid: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM cta_users WHERE user_id = $1 AND disabled = false)",
        )
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await
        .context("failed to load manager user")?;
        if !valid {
            bail!("user_ids contains an unknown user: {user_id}");
        }
    }
    sqlx::query("DELETE FROM cta_position_strategy_managers WHERE strategy_name = $1")
        .bind(strategy_name)
        .execute(&mut *tx)
        .await
        .context("failed to clear position strategy managers")?;
    for user_id in unique {
        sqlx::query(
            "INSERT INTO cta_position_strategy_managers (strategy_name, user_id) VALUES ($1, $2)",
        )
        .bind(strategy_name)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .context("failed to save position strategy manager")?;
    }
    tx.commit()
        .await
        .context("failed to commit manager update")?;
    Ok(true)
}

/// Replaces the access of one strategy in a single transaction: the
/// `open_visibility` flag decides whether every logged-in user can see it, and
/// the grant list assigns each user a view or configure level while it stays
/// private.
pub async fn set_position_grants(
    pool: &PgPool,
    strategy_name: &str,
    grants: &[PositionGrantInput],
    open_visibility: bool,
) -> Result<bool> {
    let mut unique: BTreeMap<i64, String> = BTreeMap::new();
    for grant in grants {
        let access_level = crate::auth::validate_access_level(grant.access_level.trim())?;
        unique.insert(grant.user_id, access_level.to_string());
    }
    let mut tx = pool.begin().await.context("failed to begin grant update")?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM cta_position_strategies WHERE strategy_name = $1)",
    )
    .bind(strategy_name)
    .fetch_one(&mut *tx)
    .await
    .context("failed to load position strategy")?;
    if !exists {
        return Ok(false);
    }
    for user_id in unique.keys() {
        let valid: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM cta_users WHERE user_id = $1 AND disabled = false)",
        )
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await
        .context("failed to load grant user")?;
        if !valid {
            bail!("grants contains an unknown user: {user_id}");
        }
    }
    sqlx::query("UPDATE cta_position_strategies SET open_visibility = $2 WHERE strategy_name = $1")
        .bind(strategy_name)
        .bind(open_visibility)
        .execute(&mut *tx)
        .await
        .context("failed to save position strategy visibility")?;
    sqlx::query("DELETE FROM cta_position_strategy_grants WHERE strategy_name = $1")
        .bind(strategy_name)
        .execute(&mut *tx)
        .await
        .context("failed to clear position strategy grants")?;
    for (user_id, access_level) in unique {
        sqlx::query(
            "INSERT INTO cta_position_strategy_grants (strategy_name, user_id, access_level) VALUES ($1, $2, $3)",
        )
        .bind(strategy_name)
        .bind(user_id)
        .bind(access_level)
        .execute(&mut *tx)
        .await
        .context("failed to save position strategy grant")?;
    }
    tx.commit().await.context("failed to commit grant update")?;
    Ok(true)
}

pub async fn upsert_position_strategy(
    pool: &PgPool,
    request: &SavePositionStrategyRequest,
    created_by_user_id: Option<i64>,
    updated_at_us: i64,
) -> Result<PositionStrategy> {
    validate_strategy_name(&request.strategy_name).map_err(|error| anyhow::anyhow!(error))?;
    validate_targets(&request.targets).map_err(|error| anyhow::anyhow!(error))?;
    validate_paced_twap_minutes(request.paced_twap_minutes)
        .map_err(|error| anyhow::anyhow!(error))?;
    validate_symbol_order_strategy_overrides(
        &request.targets,
        &request.symbol_order_strategy_overrides,
    )
    .map_err(|error| anyhow::anyhow!(error))?;
    let known_order_strategies = list_order_strategies(pool)
        .await?
        .into_iter()
        .map(|strategy| strategy.strategy_name)
        .collect::<BTreeSet<_>>();
    for (symbol, order_strategy_name) in &request.symbol_order_strategy_overrides {
        if !known_order_strategies.contains(order_strategy_name) {
            bail!(
                "symbol_order_strategy_overrides.{symbol} references unknown order strategy: {order_strategy_name}"
            );
        }
    }
    store_position_strategy(pool, request, created_by_user_id, updated_at_us).await
}

/// Persist a strategy after its market-specific validation and authorization.
/// Crypto and domestic targets keep distinct symbol and quantity validators.
pub(crate) async fn store_position_strategy(
    pool: &PgPool,
    request: &SavePositionStrategyRequest,
    created_by_user_id: Option<i64>,
    updated_at_us: i64,
) -> Result<PositionStrategy> {
    let targets = serde_json::to_value(&request.targets)?;
    let symbol_order_strategy_overrides =
        serde_json::to_value(&request.symbol_order_strategy_overrides)?;
    sqlx::query(
        r#"
        INSERT INTO cta_position_strategies (
            strategy_name, targets, symbol_order_strategy_overrides, created_by_user_id, updated_at_us,
            paced_twap_minutes
        )
        VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT (strategy_name) DO UPDATE SET
            targets = EXCLUDED.targets,
            symbol_order_strategy_overrides = EXCLUDED.symbol_order_strategy_overrides,
            paced_twap_minutes = EXCLUDED.paced_twap_minutes,
            updated_at_us = EXCLUDED.updated_at_us
        "#,
    )
    .bind(&request.strategy_name)
    .bind(targets)
    .bind(symbol_order_strategy_overrides)
    .bind(created_by_user_id)
    .bind(updated_at_us)
    .bind(request.paced_twap_minutes)
    .execute(pool)
    .await
    .with_context(|| format!("failed to save position strategy {}", request.strategy_name))?;
    Ok(PositionStrategy {
        strategy_name: request.strategy_name.clone(),
        targets: request.targets.clone(),
        symbol_order_strategy_overrides: request.symbol_order_strategy_overrides.clone(),
        paced_twap_minutes: request.paced_twap_minutes,
        updated_at_us,
    })
}

/// Cold configuration creation must never overwrite a name absent from a stale
/// memory snapshot. The caller checks authorization again after catalog reload.
pub(crate) async fn create_position_strategy(
    pool: &PgPool,
    request: &SavePositionStrategyRequest,
    created_by_user_id: i64,
    updated_at_us: i64,
) -> Result<()> {
    sqlx::query("INSERT INTO cta_position_strategies(strategy_name,targets,symbol_order_strategy_overrides,created_by_user_id,updated_at_us,paced_twap_minutes) VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT(strategy_name) DO NOTHING")
        .bind(&request.strategy_name).bind(serde_json::to_value(&request.targets)?)
        .bind(serde_json::to_value(&request.symbol_order_strategy_overrides)?)
        .bind(created_by_user_id).bind(updated_at_us).bind(request.paced_twap_minutes).execute(pool).await?;
    Ok(())
}

pub async fn delete_position_strategy(pool: &PgPool, strategy_name: &str) -> Result<bool> {
    let result = sqlx::query("DELETE FROM cta_position_strategies WHERE strategy_name = $1")
        .bind(strategy_name)
        .execute(pool)
        .await
        .with_context(|| format!("failed to delete position strategy {strategy_name}"))?;
    Ok(result.rows_affected() > 0)
}

#[derive(Debug, Clone)]
pub struct OrderStrategyOwner {
    pub user_id: Option<i64>,
    pub username: Option<String>,
}

impl OrderStrategyOwner {
    pub fn can_configure(&self, user: &crate::auth::AuthUser) -> bool {
        user.is_admin() || self.user_id.is_none_or(|owner| owner == user.user_id)
    }
}

pub async fn list_order_strategy_owners(
    pool: &PgPool,
) -> Result<BTreeMap<String, OrderStrategyOwner>> {
    let rows = sqlx::query("SELECT o.strategy_name, o.created_by_user_id, u.username FROM cta_order_strategies o LEFT JOIN cta_users u ON u.user_id = o.created_by_user_id")
        .fetch_all(pool).await.context("failed to load order strategy owners")?;
    rows.into_iter()
        .map(|row| {
            Ok((
                row.try_get("strategy_name")?,
                OrderStrategyOwner {
                    user_id: row.try_get("created_by_user_id")?,
                    username: row.try_get("username")?,
                },
            ))
        })
        .collect()
}

pub async fn list_order_strategies(pool: &PgPool) -> Result<Vec<OrderStrategy>> {
    let rows = sqlx::query(
        r#"
        SELECT strategy_name, algorithm, pov, chase, signal_execution_enabled,
               single_order_usdt, orders_per_batch, max_batch, maker_price_anchor,
               tick_spacing, batch_interval_ms, maker_timeout_ms, max_maker_requotes,
               target_tolerance_usdt, updated_at_us, grid, twap_minutes
        FROM cta_order_strategies
        ORDER BY strategy_name
        "#,
    )
    .fetch_all(pool)
    .await
    .context("failed to list order strategies")?;
    rows.into_iter().map(decode_order_row).collect()
}

pub async fn upsert_order_strategy(
    pool: &PgPool,
    request: &SaveOrderStrategyRequest,
    updated_at_us: i64,
    created_by_user_id: Option<i64>,
) -> Result<OrderStrategy> {
    validate_strategy_name(&request.strategy_name).map_err(|error| anyhow::anyhow!(error))?;
    request
        .order_parameters
        .validate()
        .map_err(|error| anyhow::anyhow!(error))?;
    let mut tx = pool
        .begin()
        .await
        .context("failed to begin order strategy save")?;
    sqlx::query(
        r#"
        INSERT INTO cta_order_strategies (
            strategy_name, algorithm, pov, chase, signal_execution_enabled,
            single_order_usdt, orders_per_batch, max_batch, maker_price_anchor,
            tick_spacing, batch_interval_ms, maker_timeout_ms, max_maker_requotes,
            target_tolerance_usdt, updated_at_us, grid, created_by_user_id, twap_minutes
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18)
        ON CONFLICT (strategy_name) DO UPDATE SET
            algorithm = EXCLUDED.algorithm,
            pov = EXCLUDED.pov,
            grid = EXCLUDED.grid,
            twap_minutes = EXCLUDED.twap_minutes,
            chase = EXCLUDED.chase,
            signal_execution_enabled = EXCLUDED.signal_execution_enabled,
            single_order_usdt = EXCLUDED.single_order_usdt,
            orders_per_batch = EXCLUDED.orders_per_batch,
            max_batch = EXCLUDED.max_batch,
            maker_price_anchor = EXCLUDED.maker_price_anchor,
            tick_spacing = EXCLUDED.tick_spacing,
            batch_interval_ms = EXCLUDED.batch_interval_ms,
            maker_timeout_ms = EXCLUDED.maker_timeout_ms,
            max_maker_requotes = EXCLUDED.max_maker_requotes,
            target_tolerance_usdt = EXCLUDED.target_tolerance_usdt,
            updated_at_us = EXCLUDED.updated_at_us
        "#,
    )
    .bind(&request.strategy_name)
    .bind(request.order_parameters.algorithm.as_str())
    .bind(serde_json::to_value(&request.order_parameters.pov)?)
    .bind(serde_json::to_value(&request.order_parameters.chase)?)
    .bind(request.order_parameters.signal_execution_enabled)
    .bind(request.order_parameters.single_order_usdt)
    .bind(i32::try_from(request.order_parameters.orders_per_batch)?)
    .bind(i32::try_from(request.order_parameters.max_batch)?)
    .bind(&request.order_parameters.maker_price_anchor)
    .bind(i32::try_from(request.order_parameters.tick_spacing)?)
    .bind(i32::try_from(request.order_parameters.batch_interval_ms)?)
    .bind(i32::try_from(request.order_parameters.maker_timeout_ms)?)
    .bind(i32::try_from(request.order_parameters.max_maker_requotes)?)
    .bind(request.order_parameters.target_tolerance_usdt)
    .bind(updated_at_us)
    .bind(serde_json::to_value(&request.order_parameters.grid)?)
    .bind(created_by_user_id)
    .bind(request.order_parameters.twap_minutes)
    .execute(&mut *tx)
    .await
    .with_context(|| format!("failed to save order strategy {}", request.strategy_name))?;
    tx.commit()
        .await
        .context("failed to commit order strategy save")?;
    Ok(OrderStrategy {
        strategy_name: request.strategy_name.clone(),
        order_parameters: request.order_parameters.clone(),
        updated_at_us,
    })
}

pub async fn delete_order_strategy(pool: &PgPool, strategy_name: &str) -> Result<bool> {
    if let Some(position) = list_position_strategies(pool)
        .await?
        .into_iter()
        .find(|position| {
            position
                .symbol_order_strategy_overrides
                .values()
                .any(|override_name| override_name == strategy_name)
        })
    {
        bail!(
            "order strategy {strategy_name} is referenced by position strategy {}",
            position.strategy_name
        );
    }
    let result = sqlx::query("DELETE FROM cta_order_strategies WHERE strategy_name = $1")
        .bind(strategy_name)
        .execute(pool)
        .await
        .with_context(|| format!("failed to delete order strategy {strategy_name}"))?;
    Ok(result.rows_affected() > 0)
}

pub async fn load_account_studio(pool: &PgPool, source_id: &str) -> Result<AccountStudio> {
    let bindings = list_bindings(pool, source_id).await?;
    let (fee_rates, theoretical) = crate::postgres::load_account_fee_rates(pool, source_id)
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!("source {source_id} is not registered in cta_order_sources")
        })?;
    let mut studio = AccountStudio::from_parts(
        source_id.to_string(),
        fee_rates,
        theoretical.default,
        bindings,
    );
    studio.configuration = crate::virtual_accounts::configuration(pool, source_id).await?;
    studio.pending_publishes = crate::virtual_accounts::pending(pool, source_id).await?;
    Ok(studio)
}

pub async fn save_symbol_contract_leverage(
    pool: &PgPool,
    source_id: &str,
    request: &SaveSymbolContractLeverageRequest,
    updated_at_us: i64,
) -> Result<()> {
    validate_contract_symbol(&request.symbol).map_err(|error| anyhow::anyhow!(error))?;
    validate_contract_leverage(request.contract_leverage)
        .map_err(|error| anyhow::anyhow!(error))?;
    sqlx::query(
        r#"
        INSERT INTO cta_account_symbol_leverages (
            source_id, symbol, contract_leverage, updated_at_us
        )
        VALUES ($1, $2, $3, $4)
        ON CONFLICT (source_id, symbol) DO UPDATE SET
            contract_leverage = EXCLUDED.contract_leverage,
            updated_at_us = EXCLUDED.updated_at_us
        "#,
    )
    .bind(source_id)
    .bind(&request.symbol)
    .bind(request.contract_leverage)
    .bind(updated_at_us)
    .execute(pool)
    .await
    .with_context(|| {
        format!(
            "failed to save contract leverage for {} on {source_id}",
            request.symbol
        )
    })?;
    Ok(())
}

pub async fn load_symbol_contract_leverage(
    pool: &PgPool,
    source_id: &str,
    symbol: &str,
) -> Result<Option<i32>> {
    let row = sqlx::query(
        r#"
        SELECT contract_leverage
        FROM cta_account_symbol_leverages
        WHERE source_id = $1 AND symbol = $2
        "#,
    )
    .bind(source_id)
    .bind(symbol)
    .fetch_optional(pool)
    .await
    .with_context(|| format!("failed to load contract leverage for {symbol} on {source_id}"))?;
    row.map(|row| row.try_get("contract_leverage"))
        .transpose()
        .context("failed to decode contract leverage")
}

pub async fn save_binding(
    pool: &PgPool,
    source_id: &str,
    request: &SaveBindingRequest,
    updated_at_us: i64,
    actor: Option<&crate::auth::AuthUser>,
) -> Result<AccountStudio> {
    crate::virtual_accounts::require_independent(pool, source_id).await?;
    validate_strategy_name(&request.binding_name).map_err(|error| anyhow::anyhow!(error))?;
    validate_strategy_name(&request.position_strategy_name)
        .map_err(|error| anyhow::anyhow!(error))?;
    validate_strategy_name(&request.order_strategy_name).map_err(|error| anyhow::anyhow!(error))?;
    validate_nonnegative_multiplier(request.shares, "shares")
        .map_err(|error| anyhow::anyhow!(error))?;
    if !list_position_strategies(pool)
        .await?
        .iter()
        .any(|strategy| strategy.strategy_name == request.position_strategy_name)
    {
        bail!(
            "position strategy is unknown: {}",
            request.position_strategy_name
        );
    }
    if !list_order_strategies(pool)
        .await?
        .iter()
        .any(|strategy| strategy.strategy_name == request.order_strategy_name)
    {
        bail!("order strategy is unknown: {}", request.order_strategy_name);
    }
    let mut tx = pool.begin().await?;
    let before = crate::shares_history::capture(&mut tx, source_id).await?;
    sqlx::query(
        r#"
        INSERT INTO cta_account_strategy_bindings (
            source_id, binding_name, position_strategy_name, order_strategy_name, shares, updated_at_us
        )
        VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT (source_id, binding_name) DO UPDATE SET
            position_strategy_name = EXCLUDED.position_strategy_name,
            order_strategy_name = EXCLUDED.order_strategy_name,
            shares = EXCLUDED.shares,
            updated_at_us = EXCLUDED.updated_at_us
        "#,
    )
    .bind(source_id)
    .bind(&request.binding_name)
    .bind(&request.position_strategy_name)
    .bind(&request.order_strategy_name)
    .bind(request.shares)
    .bind(updated_at_us)
    .execute(&mut *tx)
    .await
    .with_context(|| {
        format!(
            "failed to bind {} + {} as {} on {source_id}",
            request.position_strategy_name, request.order_strategy_name, request.binding_name
        )
    })?;
    crate::shares_history::record(&mut tx, before, updated_at_us, actor, "manual").await?;
    tx.commit().await?;
    load_account_studio(pool, source_id).await
}

pub async fn save_binding_shares(
    pool: &PgPool,
    source_id: &str,
    binding_name: &str,
    request: &SaveBindingSharesRequest,
    updated_at_us: i64,
    actor: Option<&crate::auth::AuthUser>,
) -> Result<AccountStudio> {
    crate::virtual_accounts::require_independent(pool, source_id).await?;
    validate_strategy_name(binding_name).map_err(|error| anyhow::anyhow!(error))?;
    validate_nonnegative_multiplier(request.shares, "shares")
        .map_err(|error| anyhow::anyhow!(error))?;
    let mut tx = pool.begin().await?;
    let before = crate::shares_history::capture(&mut tx, source_id).await?;
    let result = sqlx::query(
        r#"
        UPDATE cta_account_strategy_bindings
        SET shares = $3, updated_at_us = $4
        WHERE source_id = $1 AND binding_name = $2
        "#,
    )
    .bind(source_id)
    .bind(binding_name)
    .bind(request.shares)
    .bind(updated_at_us)
    .execute(&mut *tx)
    .await
    .with_context(|| format!("failed to save shares for {binding_name} on {source_id}"))?;
    if result.rows_affected() == 0 {
        bail!("binding is unknown: {binding_name}");
    }
    crate::shares_history::record(&mut tx, before, updated_at_us, actor, "manual").await?;
    tx.commit().await?;
    load_account_studio(pool, source_id).await
}

pub async fn delete_binding(pool: &PgPool, source_id: &str, binding_name: &str) -> Result<bool> {
    crate::virtual_accounts::require_independent(pool, source_id).await?;
    let result = sqlx::query(
        r#"
        DELETE FROM cta_account_strategy_bindings
        WHERE source_id = $1 AND binding_name = $2 AND shares = 0
        "#,
    )
    .bind(source_id)
    .bind(binding_name)
    .execute(pool)
    .await
    .with_context(|| format!("failed to delete binding {binding_name} on {source_id}"))?;
    if result.rows_affected() > 0 {
        return Ok(true);
    }
    let exists: bool = sqlx::query_scalar(
        r#"
        SELECT EXISTS (
            SELECT 1
            FROM cta_account_strategy_bindings
            WHERE source_id = $1 AND binding_name = $2
        )
        "#,
    )
    .bind(source_id)
    .bind(binding_name)
    .fetch_one(pool)
    .await
    .with_context(|| format!("failed to check binding {binding_name} on {source_id}"))?;
    if exists {
        bail!("binding must have zero shares before deletion");
    }
    Ok(false)
}

pub async fn load_binding_parts(
    pool: &PgPool,
    source_id: &str,
    binding_name: &str,
) -> Result<
    Option<(
        PositionStrategy,
        OrderStrategy,
        BTreeMap<String, OrderParameters>,
        f64,
    )>,
> {
    let row = sqlx::query(
        r#"
        SELECT
            p.strategy_name AS position_name,
            p.targets,
            p.symbol_order_strategy_overrides,
            p.paced_twap_minutes,
            p.updated_at_us AS position_updated_at_us,
            o.strategy_name AS order_name,
            o.algorithm,
            o.pov,
            o.grid,
            o.twap_minutes,
            o.chase,
            o.signal_execution_enabled,
            o.single_order_usdt,
            o.orders_per_batch,
            o.max_batch,
            o.maker_price_anchor,
            o.tick_spacing,
            o.batch_interval_ms,
            o.maker_timeout_ms,
            o.max_maker_requotes,
            o.target_tolerance_usdt,
            o.updated_at_us AS order_updated_at_us,
            b.shares
        FROM cta_account_strategy_bindings b
        JOIN cta_position_strategies p ON p.strategy_name = b.position_strategy_name
        JOIN cta_order_strategies o ON o.strategy_name = b.order_strategy_name
        WHERE b.source_id = $1 AND b.binding_name = $2
        "#,
    )
    .bind(source_id)
    .bind(binding_name)
    .fetch_optional(pool)
    .await
    .with_context(|| format!("failed to load binding {binding_name} on {source_id}"))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let position = PositionStrategy {
        strategy_name: row.try_get("position_name")?,
        targets: serde_json::from_value(row.try_get("targets")?)?,
        symbol_order_strategy_overrides: serde_json::from_value(
            row.try_get("symbol_order_strategy_overrides")?,
        )?,
        paced_twap_minutes: row.try_get("paced_twap_minutes")?,
        updated_at_us: row.try_get("position_updated_at_us")?,
    };
    let symbol_order_parameters =
        load_symbol_order_parameters(pool, &position.symbol_order_strategy_overrides).await?;
    Ok(Some((
        position,
        OrderStrategy {
            strategy_name: row.try_get("order_name")?,
            order_parameters: decode_order_parameters(&row)?,
            updated_at_us: row.try_get("order_updated_at_us")?,
        },
        symbol_order_parameters,
        row.try_get("shares")?,
    )))
}

pub(crate) async fn load_symbol_order_parameters(
    pool: &PgPool,
    overrides: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, OrderParameters>> {
    if overrides.is_empty() {
        return Ok(BTreeMap::new());
    }
    let named = list_order_strategies(pool)
        .await?
        .into_iter()
        .map(|strategy| (strategy.strategy_name, strategy.order_parameters))
        .collect::<BTreeMap<_, _>>();
    let mut resolved = BTreeMap::new();
    for (symbol, order_strategy_name) in overrides {
        let parameters = named.get(order_strategy_name).ok_or_else(|| {
            anyhow::anyhow!(
                "symbol_order_strategy_overrides.{symbol} references missing order strategy: {order_strategy_name}"
            )
        })?;
        resolved.insert(symbol.clone(), parameters.clone());
    }
    Ok(resolved)
}

pub(crate) async fn list_bindings(pool: &PgPool, source_id: &str) -> Result<Vec<AccountBinding>> {
    let rows = sqlx::query(
        r#"
        SELECT
            b.binding_name,
            b.position_strategy_name,
            b.order_strategy_name,
            b.shares,
            b.updated_at_us
        FROM cta_account_strategy_bindings b
        WHERE b.source_id = $1
        ORDER BY b.binding_name
        "#,
    )
    .bind(source_id)
    .fetch_all(pool)
    .await
    .with_context(|| format!("failed to list bindings for {source_id}"))?;
    rows.into_iter()
        .map(|row| {
            Ok(AccountBinding {
                source_id: source_id.to_string(),
                binding_name: row.try_get("binding_name")?,
                position_strategy_name: row.try_get("position_strategy_name")?,
                order_strategy_name: row.try_get("order_strategy_name")?,
                shares: row.try_get("shares")?,
                updated_at_us: row.try_get("updated_at_us")?,
            })
        })
        .collect()
}

fn decode_position_row(row: sqlx::postgres::PgRow) -> Result<PositionStrategy> {
    Ok(PositionStrategy {
        strategy_name: row.try_get("strategy_name")?,
        targets: serde_json::from_value(row.try_get("targets")?)?,
        symbol_order_strategy_overrides: serde_json::from_value(
            row.try_get("symbol_order_strategy_overrides")?,
        )?,
        paced_twap_minutes: row.try_get("paced_twap_minutes")?,
        updated_at_us: row.try_get("updated_at_us")?,
    })
}

fn decode_order_row(row: sqlx::postgres::PgRow) -> Result<OrderStrategy> {
    Ok(OrderStrategy {
        strategy_name: row.try_get("strategy_name")?,
        order_parameters: decode_order_parameters(&row)?,
        updated_at_us: row.try_get("updated_at_us")?,
    })
}

fn decode_order_parameters(row: &sqlx::postgres::PgRow) -> Result<OrderParameters> {
    let algorithm = parse_execution_algorithm(&row.try_get::<String, _>("algorithm")?)?;
    let parameters = OrderParameters {
        algorithm,
        pov: serde_json::from_value(row.try_get("pov")?)?,
        grid: serde_json::from_value(row.try_get("grid")?)?,
        twap_minutes: row.try_get("twap_minutes")?,
        chase: serde_json::from_value(row.try_get("chase")?)?,
        signal_execution_enabled: row.try_get("signal_execution_enabled")?,
        single_order_usdt: row.try_get("single_order_usdt")?,
        orders_per_batch: u32::try_from(row.try_get::<i32, _>("orders_per_batch")?)?,
        max_batch: u32::try_from(row.try_get::<i32, _>("max_batch")?)?,
        maker_price_anchor: row.try_get("maker_price_anchor")?,
        tick_spacing: u32::try_from(row.try_get::<i32, _>("tick_spacing")?)?,
        batch_interval_ms: u32::try_from(row.try_get::<i32, _>("batch_interval_ms")?)?,
        maker_timeout_ms: u32::try_from(row.try_get::<i32, _>("maker_timeout_ms")?)?,
        max_maker_requotes: u32::try_from(row.try_get::<i32, _>("max_maker_requotes")?)?,
        target_tolerance_usdt: row.try_get("target_tolerance_usdt")?,
    };
    parameters.validate().map_err(anyhow::Error::msg)?;
    Ok(parameters)
}

fn parse_execution_algorithm(value: &str) -> Result<ExecutionAlgorithm> {
    match value {
        "batch" => Ok(ExecutionAlgorithm::Batch),
        "pov" => Ok(ExecutionAlgorithm::Pov),
        "chase" => Ok(ExecutionAlgorithm::Chase),
        "ctaker" => Ok(ExecutionAlgorithm::Ctaker),
        "grid" => Ok(ExecutionAlgorithm::Grid),
        "paced_twap" => Ok(ExecutionAlgorithm::PacedTwap),
        value => bail!("unknown order strategy algorithm: {value}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_template_allowlist_filters_catalog_references_by_user() {
        let mut config =
            crate::config::AppConfig::load(std::path::Path::new("config/cta-manager.example.toml"))
                .unwrap();
        config.dashboard.order_strategy_allowlists.insert(
            "sbh".into(),
            vec!["default_order".into(), "sbh_attemp4_h45_o2".into()],
        );
        config.validate().unwrap();
        let restricted = OrderTemplateAccess::for_user(&config, "SBH");
        let unrestricted = OrderTemplateAccess::for_user(&config, "other");
        assert!(restricted.allows("default_order"));
        assert!(restricted.allows("sbh_attemp4_h45_o2"));
        assert!(!restricted.allows("attemp4_h45_o2"));
        assert!(unrestricted.allows("attemp4_h45_o2"));

        let mut overrides = BTreeMap::from([
            ("BTCUSDT".into(), "attemp4_h45_o2".into()),
            ("ETHUSDT".into(), "sbh_attemp4_h45_o2".into()),
        ]);
        restricted.filter_overrides(&mut overrides);
        assert_eq!(
            overrides,
            BTreeMap::from([("ETHUSDT".into(), "sbh_attemp4_h45_o2".into())]),
        );

        let studio = AccountStudio::from_parts(
            "source".into(),
            FeeRates {
                maker: 0.0,
                taker: 0.0,
                by_quote: BTreeMap::new(),
            },
            0.0,
            vec![AccountBinding {
                source_id: "source".into(),
                binding_name: "position".into(),
                position_strategy_name: "position".into(),
                order_strategy_name: "attemp4_h45_o2".into(),
                shares: 1.0,
                updated_at_us: 1,
            }],
        );
        let redacted = restricted.account_studio(studio.clone());
        assert_eq!(redacted.bindings[0].order_strategy_name, "");
        assert_eq!(redacted.bindings[0].shares, studio.bindings[0].shares);
        assert_eq!(unrestricted.account_studio(studio.clone()), studio);
    }

    #[test]
    fn position_creator_permissions_agree_for_catalog_and_write_checks() {
        let mut access = PositionAccess {
            created_by_user_id: Some(3),
            publish_token_hash: None,
            open_visibility: false,
            manager_user_ids: vec![7],
            grants: BTreeMap::from([(11, "view".into()), (12, "configure".into())]),
        };
        // Ownership works without an explicit grant and cannot be downgraded
        // by a redundant view grant. Public visibility never grants configure.
        for owner_view_grant in [false, true] {
            if owner_view_grant {
                access.grants.insert(3, "view".into());
            }
            for open_visibility in [false, true] {
                access.open_visibility = open_visibility;
                let visibility = PositionVisibility {
                    strategy_name: "owned".into(),
                    created_by_user_id: access.created_by_user_id,
                    open_visibility,
                    manager_user_ids: access.manager_user_ids.clone(),
                    grants: access.grants.clone(),
                };
                for (user_id, private_view, configure) in [
                    (3, true, true),
                    (7, true, true),
                    (11, true, false),
                    (12, true, true),
                    (99, false, false),
                ] {
                    assert_eq!(
                        access.user_can_view(user_id),
                        private_view || open_visibility
                    );
                    assert_eq!(
                        visibility.user_can_view(user_id),
                        access.user_can_view(user_id)
                    );
                    assert_eq!(access.user_can_configure(user_id), configure);
                    assert_eq!(visibility.user_can_configure(user_id), configure);
                    assert_eq!(access.user_can_manage_grants(user_id), configure);
                }
            }
        }
        access.created_by_user_id = None;
        access.grants.remove(&3);
        assert!(!access.user_can_configure(3));
    }

    #[test]
    fn coin_targets_and_overrides_share_one_canonical_symbol_and_keep_base_units() {
        let mut request: SavePositionStrategyRequest = serde_json::from_value(serde_json::json!({
            "strategy_name": "coin",
            "targets": {"btcUSD_perp": {"qty": 0.01, "signal": 1}},
            "symbol_order_strategy_overrides": {"BTCUSD_PERP": "fast"}
        }))
        .unwrap();
        request.normalize_symbols().unwrap();
        validate_targets(&request.targets).unwrap();
        validate_symbol_order_strategy_overrides(
            &request.targets,
            &request.symbol_order_strategy_overrides,
        )
        .unwrap();
        assert_eq!(request.symbol_order_strategy_overrides["BTCUSD"], "fast");
        assert_eq!(request.targets["BTCUSD"].qty, 0.01);
        let scaled = scale_targets(&request.targets, 2.0);
        assert_eq!(scaled["BTCUSD"].qty, 0.02);
        assert_eq!(scaled["BTCUSD"].signal, 1);
        let mut duplicate: SavePositionStrategyRequest =
            serde_json::from_value(serde_json::json!({
                "strategy_name": "coin", "targets": {"BTCUSD_PERP": 0.01, "BTCUSD": 0.02}
            }))
            .unwrap();
        assert!(duplicate.normalize_symbols().is_err());
    }

    #[test]
    fn binding_shares_are_the_only_target_multiplier() {
        let targets = BTreeMap::from([(
            "BTCUSDT".into(),
            TargetPosition {
                clear: false,
                qty: -0.006,
                signal: -1,
            },
        )]);
        let scaled = scale_targets(&targets, 3.0);
        assert!((scaled["BTCUSDT"].qty + 0.018).abs() < 1e-12);
        assert_eq!(scaled["BTCUSDT"].signal, -1);

        let stopped = scale_targets(&targets, 0.0);
        assert_eq!(stopped["BTCUSDT"].qty.to_bits(), 0.0_f64.to_bits());
        assert_eq!(stopped["BTCUSDT"].signal, -1);
    }

    #[test]
    fn symbol_order_strategy_overrides_require_a_target_and_valid_template_name() {
        let targets = BTreeMap::from([(
            "BTCUSDT".to_string(),
            TargetPosition {
                clear: false,
                qty: 0.1,
                signal: 0,
            },
        )]);
        assert!(
            validate_symbol_order_strategy_overrides(
                &targets,
                &BTreeMap::from([("BTCUSDT".to_string(), "fast_order".to_string())]),
            )
            .is_ok()
        );
        assert!(
            validate_symbol_order_strategy_overrides(
                &targets,
                &BTreeMap::from([("ETHUSDT".to_string(), "fast_order".to_string())]),
            )
            .is_err()
        );
        assert!(
            validate_symbol_order_strategy_overrides(
                &targets,
                &BTreeMap::from([("BTCUSDT".to_string(), "bad/template".to_string())]),
            )
            .is_err()
        );
    }

    #[test]
    fn official_unicode_symbols_are_valid_targets_and_overrides() {
        let targets = BTreeMap::from([(
            "龙虾USDT".to_string(),
            TargetPosition {
                clear: false,
                qty: 0.1,
                signal: 0,
            },
        )]);
        assert!(validate_targets(&targets).is_ok());
        assert!(
            validate_symbol_order_strategy_overrides(
                &targets,
                &BTreeMap::from([("龙虾USDT".to_string(), "fast_order".to_string())]),
            )
            .is_ok()
        );
    }

    #[test]
    fn shares_must_be_nonnegative_and_finite() {
        assert!(validate_nonnegative_multiplier(2.0, "shares").is_ok());
        assert!(validate_nonnegative_multiplier(0.0, "shares").is_ok());
        assert!(validate_nonnegative_multiplier(-1.0, "shares").is_err());
        assert!(validate_nonnegative_multiplier(f64::NAN, "shares").is_err());
        assert!(validate_nonnegative_multiplier(f64::INFINITY, "shares").is_err());
    }

    #[test]
    fn fee_rates_accept_any_finite_fraction() {
        assert!(validate_estimated_fee_rate(0.0).is_ok());
        assert!(validate_estimated_fee_rate(0.0004).is_ok());
        assert!(validate_estimated_fee_rate(-4.0).is_ok());
        assert!(validate_estimated_fee_rate(4.0).is_ok());
        assert!(validate_estimated_fee_rate(f64::NAN).is_err());
        assert!(validate_estimated_fee_rate(f64::INFINITY).is_err());
        assert!(validate_account_fee_rates(-0.00005, 0.000146).is_ok());
        assert!(validate_account_fee_rates(-100.0, -200.0).is_ok());
    }

    #[test]
    fn theoretical_twap_fee_defaults_to_account_maker_taker_average() {
        let default = resolve_theoretical_twap_fee_rate(-0.00005, 0.00015, None).unwrap();
        assert!((default - 0.00005).abs() < 1e-12);
        assert_eq!(
            resolve_theoretical_twap_fee_rate(-0.00005, 0.00015, Some(0.00008)).unwrap(),
            0.00008
        );
    }

    #[test]
    fn contract_leverage_must_be_a_supported_integer() {
        assert!(validate_contract_leverage(5).is_ok());
        assert!(validate_contract_leverage(1).is_ok());
        assert!(validate_contract_leverage(125).is_ok());
        assert!(validate_contract_leverage(0).is_err());
        assert!(validate_contract_leverage(126).is_err());
        assert!(validate_contract_leverage(-1).is_err());
        assert!(validate_contract_symbol("BTCUSDT").is_ok());
        assert!(validate_contract_symbol("龙虾USDT").is_ok());
        assert!(validate_contract_symbol("btc").is_err());
        assert!(validate_contract_symbol("龙虾 USDT").is_err());
    }
}

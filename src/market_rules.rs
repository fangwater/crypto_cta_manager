use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

use crate::config::SourceConfig;
use crate::redis_runtime::RedisRuntime;
use crate::target_proxy::{OkxUnitPrefixes, confirm_okx_unit_prefix, okx_unit_prefix_destination};
mod rapidx;
mod unified;

const REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketRule {
    pub status: String,
    pub base_asset: String,
    pub quote_asset: String,
    pub price_tick: String,
    pub qty_step: String,
    pub min_qty: String,
    pub min_notional: Option<String>,
    pub contract_multiplier: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketRulesSnapshot {
    pub venue: String,
    pub execution_backend: String,
    pub portfolio_id: Option<String>,
    pub fetched_at_us: i64,
    pub symbols: BTreeMap<String, MarketRule>,
}

impl MarketRulesSnapshot {
    pub fn validate(&self) -> Result<()> {
        match (
            self.execution_backend.as_str(),
            self.portfolio_id.as_deref(),
        ) {
            ("native", None) => {}
            ("ltp", Some(id))
                if matches!(
                    self.venue.as_str(),
                    "binance-futures" | "okex-futures" | "binance-margin" | "okex-margin"
                ) =>
            {
                validate_portfolio(id)?
            }
            _ => bail!("invalid market-rules backend/account scope"),
        }
        if !matches!(
            self.venue.as_str(),
            "binance-futures"
                | "binance-coin-futures"
                | "okex-futures"
                | "binance-margin"
                | "okex-margin"
                | "bybit-futures"
                | "bitget-futures"
        ) {
            bail!("unsupported market-rules venue: {}", self.venue);
        }
        if self.fetched_at_us <= 0 {
            bail!("market-rules fetched_at_us must be positive");
        }
        if self.symbols.is_empty() {
            bail!("market-rules snapshot is empty for venue {}", self.venue);
        }
        for (symbol, rule) in &self.symbols {
            if symbol.is_empty() || symbol.to_uppercase() != *symbol {
                bail!("market-rules symbol is not normalized: {symbol}");
            }
            if rule.status.trim().is_empty()
                || rule.base_asset.trim().is_empty()
                || rule.quote_asset.trim().is_empty()
            {
                bail!("market-rules identity fields are empty: {symbol}");
            }
            validate_positive_decimal(symbol, "price_tick", &rule.price_tick)?;
            validate_positive_decimal(symbol, "qty_step", &rule.qty_step)?;
            validate_positive_decimal(symbol, "min_qty", &rule.min_qty)?;
            if let Some(value) = rule.min_notional.as_deref() {
                validate_positive_decimal(symbol, "min_notional", value)?;
            }
            if let Some(value) = rule.contract_multiplier.as_deref() {
                validate_positive_decimal(symbol, "contract_multiplier", value)?;
            }
        }
        Ok(())
    }
}

fn validate_positive_decimal(symbol: &str, field: &str, value: &str) -> Result<()> {
    let parsed = value
        .parse::<f64>()
        .with_context(|| format!("market-rules {field} is not a decimal: {symbol}={value}"))?;
    if !parsed.is_finite() || parsed <= 0.0 {
        bail!("market-rules {field} must be positive: {symbol}={value}");
    }
    Ok(())
}

pub fn spawn(sources: Vec<SourceConfig>, redis: RedisRuntime, local_ip: Option<std::net::IpAddr>) {
    tokio::spawn(async move {
        let client = match Client::builder()
            .no_proxy()
            .local_address(local_ip)
            .timeout(REQUEST_TIMEOUT)
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                warn!(error = %error, "failed to build market-rules HTTP client");
                return;
            }
        };
        let mut timer = tokio::time::interval(REFRESH_INTERVAL);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            timer.tick().await;
            refresh_all(&client, &redis, &sources).await;
        }
    });
}

async fn refresh_all(client: &Client, redis: &RedisRuntime, sources: &[SourceConfig]) {
    let mut native_snapshots = BTreeMap::new();
    for account in sources.iter().filter(|source| source.enabled) {
        let markets = match crate::exec_routing::markets(account) {
            Ok(markets) => markets,
            Err(error) => {
                warn!(source_id = account.id, error = %error, "market-rules account routing failed");
                continue;
            }
        };
        for venue in markets {
            let mut scoped_source = account.clone();
            scoped_source.venue = venue;
            let source = &scoped_source;
            let snapshot = match fetch_source_snapshot(client, source, &mut native_snapshots).await
            {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    warn!(source_id = source.id, error = %error, "market-rules refresh failed; retaining last good snapshot");
                    continue;
                }
            };
            let symbol_count = snapshot.symbols.len();
            match redis.publish_market_rules(source, &snapshot).await {
                Ok(()) => info!(
                    source_id = source.id,
                    venue = source.venue,
                    fetched_at_us = snapshot.fetched_at_us,
                    symbols = symbol_count,
                    "market-rules snapshot published"
                ),
                Err(error) => warn!(
                    source_id = source.id,
                    venue = source.venue,
                    error = %error,
                    "market-rules Redis publish failed; retaining last good snapshot"
                ),
            }
        }
    }
    if sources.iter().any(|source| {
        source.enabled
            && source
                .target_proxy
                .as_ref()
                .is_some_and(|proxy| proxy.auto_binance_unit_prefixes)
    }) {
        match fetch_okx_unit_prefixes(client, &mut native_snapshots).await {
            Ok(snapshot) => {
                info!(
                    symbols = snapshot.mappings.len(),
                    "OKX unit-prefix mappings refreshed"
                );
                redis.update_okx_unit_prefixes(snapshot);
            }
            Err(error) => {
                warn!(%error, "OKX unit-prefix refresh failed; retaining last good proof")
            }
        }
    }
}

async fn fetch_okx_unit_prefixes(
    client: &Client,
    native_snapshots: &mut BTreeMap<String, MarketRulesSnapshot>,
) -> Result<OkxUnitPrefixes> {
    for venue in ["binance-futures", "okex-futures"] {
        if !native_snapshots.contains_key(venue) {
            let snapshot = fetch_snapshot(client, venue).await?;
            native_snapshots.insert(venue.into(), snapshot);
        }
    }
    let binance = &native_snapshots["binance-futures"];
    let okx = &native_snapshots["okex-futures"];
    let mut mappings = BTreeMap::new();
    let candidates: Vec<_> = binance
        .symbols
        .iter()
        .filter(|(input, rule)| {
            rule.status == "TRADING"
                && rule.quote_asset == "USDT"
                && input.strip_suffix("USDT") == Some(rule.base_asset.as_str())
        })
        .filter_map(|(input, _)| {
            okx_unit_prefix_destination(okx, input).map(|(symbol, scale)| (input, symbol, scale))
        })
        .collect();
    for batch in candidates.chunks(8) {
        let mut lookups = tokio::task::JoinSet::new();
        for (input, destination, scale) in batch.iter().cloned() {
            let client = client.clone();
            let input = input.clone();
            lookups.spawn(async move {
                let mut url = reqwest::Url::parse("https://fapi.binance.com/fapi/v1/constituents")?;
                url.query_pairs_mut().append_pair("symbol", &input);
                let index = get_json(&client, url.as_str()).await?;
                anyhow::ensure!(
                    index["symbol"].as_str() == Some(input.as_str())
                        && index["constituents"].is_array(),
                    "invalid Binance index response for {input}"
                );
                let mapping = confirm_okx_unit_prefix(&input, destination, scale, &index);
                Ok::<_, anyhow::Error>((input, mapping))
            });
        }
        while let Some(result) = lookups.join_next().await {
            let (input, mapping) = result??;
            if let Some(mapping) = mapping {
                mappings.insert(input, mapping);
            }
        }
    }
    Ok(OkxUnitPrefixes {
        fetched_at_us: binance.fetched_at_us.min(okx.fetched_at_us),
        mappings,
    })
}

fn validate_portfolio(id: &str) -> Result<()> {
    anyhow::ensure!(
        !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_digit()),
        "invalid RapidX portfolio identity"
    );
    Ok(())
}

pub(crate) fn execution_backend(
    venue: &str,
    values: &BTreeMap<String, String>,
) -> Result<&'static str> {
    let exchange = match venue {
        "binance-futures" | "binance-coin-futures" | "binance-margin" => "binance",
        "okex-futures" | "okex-margin" => "okex",
        "bybit-futures" => "bybit",
        "bitget-futures" => "bitget",
        _ => bail!("unsupported rule venue"),
    };
    let parse = |value: &str| -> Result<&'static str> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "native" | "exchange" | "direct" => Ok("native"),
            "ltp" | "rapidx" | "liquidity" | "liquiditytech" => Ok("ltp"),
            _ => bail!("invalid execution backend in source env"),
        }
    };
    let default = parse(
        values
            .get("TRADE_ENGINE_EXEC_BACKEND")
            .map(String::as_str)
            .unwrap_or(""),
    )?;
    let mut wildcard = None;
    let mut specific = None;
    for entry in values
        .get("TRADE_ENGINE_EXEC_BACKEND_MAP")
        .map(String::as_str)
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (key, value) = entry
            .split_once('=')
            .context("backend map requires exchange=backend")?;
        let backend = parse(value)?;
        let key = key.trim().to_ascii_lowercase();
        if key == "*" {
            anyhow::ensure!(
                wildcard.replace(backend).is_none(),
                "duplicate wildcard backend mapping"
            );
        } else {
            anyhow::ensure!(
                matches!(
                    key.as_str(),
                    "binance" | "okex" | "bybit" | "bitget" | "gate" | "hyperliquid"
                ),
                "unknown exchange in backend map"
            );
            if key == exchange {
                anyhow::ensure!(
                    specific.replace(backend).is_none(),
                    "duplicate exchange backend mapping"
                );
            }
        }
    }
    let backend = specific.or(wildcard).unwrap_or(default);
    anyhow::ensure!(
        backend == "native"
            || matches!(
                venue,
                "binance-futures" | "okex-futures" | "binance-margin" | "okex-margin"
            ),
        "RapidX rules are unsupported for venue {venue}"
    );
    Ok(backend)
}

pub(crate) fn source_values(source: &SourceConfig) -> Result<BTreeMap<String, String>> {
    if source.is_paper() {
        // No Exec env: paper accounts use the public native venue rules.
        return Ok(BTreeMap::new());
    }
    let path = source.env_path();
    match std::fs::metadata(&path) {
        Ok(_) => crate::exchange_leverage::parse_env_file(&path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && source.env_path.is_none() => {
            // Public native rules remain available for sources without a local Exec.
            // RapidX Exec rejects this native provenance until its env is supplied.
            Ok(BTreeMap::new())
        }
        Err(err) => Err(err).context("read source environment metadata"),
    }
}

async fn fetch_source_snapshot(
    client: &Client,
    source: &SourceConfig,
    native_snapshots: &mut BTreeMap<String, MarketRulesSnapshot>,
) -> Result<MarketRulesSnapshot> {
    let values = source_values(source)?;
    let backend = execution_backend(&source.venue, &values)?;
    if backend == "native" {
        if let Some(snapshot) = native_snapshots.get(&source.venue) {
            return Ok(snapshot.clone());
        }
        let snapshot = fetch_snapshot(client, &source.venue).await?;
        native_snapshots.insert(source.venue.clone(), snapshot.clone());
        return Ok(snapshot);
    }
    let portfolio = values
        .get("LTP_PORTFOLIO_ID")
        .context("LTP_PORTFOLIO_ID missing from source env")?;
    validate_portfolio(portfolio)?;
    // RapidX sym/info is authenticated and must use this account's trading egress.
    let signed_client = Client::builder()
        .no_proxy()
        .local_address(crate::bfusd_auto::account_fixed_ip(source)?)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("build account-bound RapidX rules client")?;
    // All RapidX source requests share this worker; even failed requests stay paced.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let snapshot = MarketRulesSnapshot {
        venue: source.venue.clone(),
        execution_backend: backend.into(),
        portfolio_id: Some(portfolio.clone()),
        fetched_at_us: now_us(),
        symbols: rapidx::fetch(&signed_client, &source.venue, &values).await?,
    };
    snapshot.validate()?;
    Ok(snapshot)
}

async fn fetch_snapshot(client: &Client, venue: &str) -> Result<MarketRulesSnapshot> {
    let symbols = match venue {
        "binance-futures" => fetch_binance_futures(client).await?,
        "binance-coin-futures" => fetch_binance_coin_futures(client).await?,
        "okex-futures" => fetch_okx_futures(client).await?,
        "okex-margin" => fetch_okx_spot(client).await?,
        "bybit-futures" => unified::fetch_bybit(client, "https://api.bybit.com").await?,
        "bitget-futures" => unified::fetch_bitget(client, "https://api.bitget.com").await?,
        _ => bail!("unsupported market-rules venue: {venue}"),
    };
    let snapshot = MarketRulesSnapshot {
        venue: venue.to_string(),
        execution_backend: "native".into(),
        portfolio_id: None,
        fetched_at_us: now_us(),
        symbols,
    };
    snapshot.validate()?;
    Ok(snapshot)
}

async fn fetch_binance_futures(client: &Client) -> Result<BTreeMap<String, MarketRule>> {
    let value = get_json(client, "https://fapi.binance.com/fapi/v1/exchangeInfo").await?;
    parse_binance(&value, "status", false)
}

#[cfg(test)]
fn parse_binance_futures(value: &Value) -> Result<BTreeMap<String, MarketRule>> {
    parse_binance(value, "status", false)
}

async fn fetch_binance_coin_futures(client: &Client) -> Result<BTreeMap<String, MarketRule>> {
    let value = get_json(client, "https://dapi.binance.com/dapi/v1/exchangeInfo").await?;
    parse_binance(&value, "contractStatus", true)
}

fn parse_binance(
    value: &Value,
    status_field: &str,
    has_contract_size: bool,
) -> Result<BTreeMap<String, MarketRule>> {
    let rows = value
        .get("symbols")
        .and_then(Value::as_array)
        .context("Binance exchangeInfo omitted symbols")?;
    let mut symbols = BTreeMap::new();
    for row in rows {
        if !matches!(
            row.get("contractType").and_then(Value::as_str),
            Some("PERPETUAL" | "TRADIFI_PERPETUAL")
        ) {
            continue;
        }
        let symbol = crate::order_config::normalize_exec_symbol(required_string(row, "symbol")?)
            .map_err(anyhow::Error::msg)?;
        let filters = row
            .get("filters")
            .and_then(Value::as_array)
            .with_context(|| format!("Binance exchangeInfo omitted filters: {symbol}"))?;
        let mut price_tick = None;
        let mut qty_step = None;
        let mut min_qty = None;
        let mut min_notional = None;
        for filter in filters {
            match filter.get("filterType").and_then(Value::as_str) {
                Some("PRICE_FILTER") => price_tick = json_decimal(filter, "tickSize"),
                Some("LOT_SIZE") => {
                    qty_step = json_decimal(filter, "stepSize");
                    min_qty = json_decimal(filter, "minQty");
                }
                Some("MIN_NOTIONAL") | Some("NOTIONAL") => {
                    min_notional = json_decimal(filter, "notional")
                        .or_else(|| json_decimal(filter, "minNotional"));
                }
                _ => {}
            }
        }
        let rule = MarketRule {
            status: required_string(row, status_field)?.to_string(),
            base_asset: required_string(row, "baseAsset")?.to_uppercase(),
            quote_asset: required_string(row, "quoteAsset")?.to_uppercase(),
            price_tick: price_tick
                .with_context(|| format!("Binance missing price tick: {symbol}"))?,
            qty_step: qty_step.with_context(|| format!("Binance missing qty step: {symbol}"))?,
            min_qty: min_qty.with_context(|| format!("Binance missing min qty: {symbol}"))?,
            min_notional,
            contract_multiplier: if has_contract_size {
                json_decimal(row, "contractSize")
                    .with_context(|| format!("Binance missing contract size: {symbol}"))?
                    .into()
            } else {
                Some("1".to_string())
            },
        };
        if symbols.insert(symbol.clone(), rule).is_some() {
            bail!("duplicate Binance symbol: {symbol}");
        }
    }
    Ok(symbols)
}

async fn fetch_okx_futures(client: &Client) -> Result<BTreeMap<String, MarketRule>> {
    let value = get_json(
        client,
        "https://www.okx.com/api/v5/public/instruments?instType=SWAP",
    )
    .await?;
    parse_okx_futures(&value)
}

async fn fetch_okx_spot(client: &Client) -> Result<BTreeMap<String, MarketRule>> {
    let value = get_json(
        client,
        "https://www.okx.com/api/v5/public/instruments?instType=SPOT",
    )
    .await?;
    parse_okx_spot(&value)
}

fn parse_okx_spot(value: &Value) -> Result<BTreeMap<String, MarketRule>> {
    if value.get("code").and_then(Value::as_str) != Some("0") {
        bail!("OKX spot instruments request failed");
    }
    let rows = value
        .get("data")
        .and_then(Value::as_array)
        .context("OKX spot instruments omitted data")?;
    let mut symbols = BTreeMap::new();
    for row in rows {
        if row.get("quoteCcy").and_then(Value::as_str) != Some("USDT") {
            continue;
        }
        let base = required_string(row, "baseCcy")?;
        let inst_id = required_string(row, "instId")?;
        anyhow::ensure!(
            inst_id == format!("{base}-USDT"),
            "invalid OKX spot identity: {inst_id}"
        );
        let symbol = format!("{base}USDT");
        let rule = MarketRule {
            status: required_string(row, "state")?.into(),
            base_asset: base.into(),
            quote_asset: "USDT".into(),
            price_tick: required_string(row, "tickSz")?.into(),
            qty_step: required_string(row, "lotSz")?.into(),
            min_qty: required_string(row, "minSz")?.into(),
            min_notional: None,
            contract_multiplier: None,
        };
        if symbols.insert(symbol.clone(), rule).is_some() {
            bail!("duplicate OKX spot symbol: {symbol}");
        }
    }
    Ok(symbols)
}

fn parse_okx_futures(value: &Value) -> Result<BTreeMap<String, MarketRule>> {
    if value.get("code").and_then(Value::as_str) != Some("0") {
        bail!(
            "OKX instruments request failed: code={:?} msg={:?}",
            value.get("code"),
            value.get("msg")
        );
    }
    let rows = value
        .get("data")
        .and_then(Value::as_array)
        .context("OKX instruments omitted data")?;
    let mut symbols = BTreeMap::new();
    for row in rows {
        if row.get("ctType").and_then(Value::as_str) != Some("linear")
            || row.get("settleCcy").and_then(Value::as_str) != Some("USDT")
        {
            continue;
        }
        let inst_id = required_string(row, "instId")?;
        let symbol = inst_id.replace("-SWAP", "").replace('-', "").to_uppercase();
        // mkt_signal OkexProvider::parse_swap_response:
        // contract size = ctVal × ctMult; a missing or unparseable component is 1.
        // SWAP rows have no notional floor, so min_notional stays empty and minSz
        // is the quantity minimum.
        let ct_val = okx_contract_component(row, "ctVal");
        let ct_mult = okx_contract_component(row, "ctMult");
        let contract_size = ct_val * ct_mult;
        if !contract_size.is_finite() || contract_size <= 0.0 {
            bail!("OKX contract size is not positive: {symbol} ctVal={ct_val} ctMult={ct_mult}");
        }
        let rule = MarketRule {
            status: required_string(row, "state")?.to_string(),
            base_asset: inst_id.split('-').next().unwrap_or_default().to_uppercase(),
            quote_asset: "USDT".to_string(),
            price_tick: required_string(row, "tickSz")?.to_string(),
            qty_step: required_string(row, "lotSz")?.to_string(),
            min_qty: required_string(row, "minSz")?.to_string(),
            min_notional: None,
            contract_multiplier: Some(contract_size.to_string()),
        };
        if symbols.insert(symbol.clone(), rule).is_some() {
            bail!("duplicate OKX symbol: {symbol}");
        }
    }
    Ok(symbols)
}

async fn get_json(client: &Client, url: &str) -> Result<Value> {
    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    let status = response.status();
    if !status.is_success() {
        bail!("GET {url} failed with HTTP {status}");
    }
    response
        .json::<Value>()
        .await
        .with_context(|| format!("decode JSON from {url}"))
}

fn required_string<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .with_context(|| format!("required field is missing: {field}"))
}

fn json_decimal(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(|value| {
            value
                .as_str()
                .map(str::to_string)
                .or_else(|| Some(value.to_string()))
        })
        .filter(|value| !value.is_empty())
}

fn okx_contract_component(row: &Value, field: &str) -> f64 {
    row.get(field)
        .and_then(Value::as_str)
        .and_then(|value| value.parse().ok())
        .unwrap_or(1.0)
}

fn now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or(1)
        .max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn okx_spot_rules_filter_quotes_and_preserve_base_precision_and_status() {
        let value = serde_json::json!({"code":"0", "data":[
            {"instId":"BTC-USDT", "baseCcy":"BTC", "quoteCcy":"USDT", "state":"live", "tickSz":"0.1", "lotSz":"0.00000001", "minSz":"0.00001"},
            {"instId":"ETH-USDT", "baseCcy":"ETH", "quoteCcy":"USDT", "state":"suspend", "tickSz":"0.01", "lotSz":"0.000001", "minSz":"0.0001"},
            {"instId":"BTC-USDC", "baseCcy":"BTC", "quoteCcy":"USDC", "state":"live"}
        ]});
        let rules = parse_okx_spot(&value).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules["BTCUSDT"].qty_step, "0.00000001");
        assert_eq!(rules["BTCUSDT"].min_qty, "0.00001");
        assert_eq!(rules["ETHUSDT"].status, "suspend");
        assert!(
            rules
                .values()
                .all(|rule| rule.contract_multiplier.is_none())
        );
        MarketRulesSnapshot {
            venue: "okex-margin".into(),
            execution_backend: "native".into(),
            portfolio_id: None,
            fetched_at_us: 1,
            symbols: rules,
        }
        .validate()
        .unwrap();
        let mut bad = value.clone();
        bad["data"][0]["instId"] = "ETH-USDT".into();
        assert!(parse_okx_spot(&bad).is_err());
        bad = value.clone();
        bad["data"][1] = bad["data"][0].clone();
        assert!(parse_okx_spot(&bad).is_err());
        assert!(parse_okx_spot(&serde_json::json!({"code":"50000","data":[]})).is_err());
    }

    #[tokio::test]
    #[ignore = "read-only public OKX API smoke test"]
    async fn live_okx_unified_public_rules() {
        // Public-only development smoke may use the developer's HTTP proxy.
        // The production worker above retains its explicit source binding.
        let client = Client::builder().timeout(REQUEST_TIMEOUT).build().unwrap();
        for venue in ["okex-futures", "okex-margin"] {
            let snapshot = fetch_snapshot(&client, venue).await.unwrap();
            snapshot.validate().unwrap();
            assert!(snapshot.symbols.contains_key("BTCUSDT"));
            if venue == "okex-margin" {
                assert!(
                    snapshot
                        .symbols
                        .values()
                        .all(|rule| rule.contract_multiplier.is_none())
                );
            }
            eprintln!("{venue}: {} USDT rules", snapshot.symbols.len());
        }
    }

    #[tokio::test]
    #[ignore = "read-only public exchange API smoke test"]
    async fn live_uta_public_rules() {
        let client = Client::builder()
            .no_proxy()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap();
        for venue in ["bybit-futures", "bitget-futures"] {
            let snapshot = fetch_snapshot(&client, venue).await.unwrap();
            snapshot.validate().unwrap();
            assert!(snapshot.symbols.contains_key("BTCUSDT"));
            assert!(
                snapshot
                    .symbols
                    .values()
                    .all(|rule| rule.quote_asset == "USDT")
            );
            eprintln!("{venue}: {} USDT perpetual rules", snapshot.symbols.len());
        }
    }

    #[test]
    fn source_backend_matches_exec_mapping_precedence_and_fails_closed() {
        for mapping in ["*=native,okex=rapidx", "okex=rapidx,*=native"] {
            let values = BTreeMap::from([("TRADE_ENGINE_EXEC_BACKEND_MAP".into(), mapping.into())]);
            assert_eq!(execution_backend("okex-futures", &values).unwrap(), "ltp");
            assert_eq!(
                execution_backend("binance-futures", &values).unwrap(),
                "native"
            );
        }
        for mapping in [
            "okx=rapidx",
            "okex=typo",
            "okex=rapidx,okex=native",
            "*=native,*=rapidx",
            "rapidx",
        ] {
            let values = BTreeMap::from([("TRADE_ENGINE_EXEC_BACKEND_MAP".into(), mapping.into())]);
            assert!(execution_backend("okex-futures", &values).is_err());
        }
        let values = BTreeMap::from([("TRADE_ENGINE_EXEC_BACKEND".into(), "rapidx".into())]);
        assert!(execution_backend("binance-coin-futures", &values).is_err());
        assert!(validate_portfolio("../123").is_err());
        assert!(validate_portfolio("123").is_ok());
    }

    #[test]
    fn explicit_missing_env_never_falls_back_to_native() {
        let root = tempfile::tempdir().unwrap();
        let mut source: SourceConfig = toml::from_str(&format!(
            "id='fixture'\naccount='fixture'\nvenue='okex-futures'\nrocksdb_path='{}'\n",
            root.path().join("data/persist_manager").display()
        ))
        .unwrap();
        assert!(source_values(&source).unwrap().is_empty());
        source.env_path = Some(root.path().join("missing.env"));
        assert!(source_values(&source).is_err());
        let path = root.path().join("fixture.env");
        std::fs::write(&path, "export TRADE_ENGINE_EXEC_BACKEND_MAP='binance=native,okex=rapidx'\nexport LTP_PORTFOLIO_ID='123'\n").unwrap();
        source.env_path = Some(path);
        let values = source_values(&source).unwrap();
        assert_eq!(execution_backend(&source.venue, &values).unwrap(), "ltp");
        assert_eq!(values["LTP_PORTFOLIO_ID"], "123");
    }

    #[test]
    fn parses_binance_unicode_symbol_filters() {
        let value = serde_json::json!({
            "symbols": [{
                "symbol": "牛来USDT",
                "contractType": "PERPETUAL",
                "status": "TRADING",
                "baseAsset": "牛来",
                "quoteAsset": "USDT",
                "filters": [
                    {"filterType": "PRICE_FILTER", "tickSize": "0.0001"},
                    {"filterType": "LOT_SIZE", "minQty": "1", "stepSize": "1"},
                    {"filterType": "MIN_NOTIONAL", "notional": "5"}
                ]
            }]
        });
        let symbols = parse_binance_futures(&value).unwrap();
        let rule = symbols.get("牛来USDT").unwrap();
        assert_eq!(rule.price_tick, "0.0001");
        assert_eq!(rule.qty_step, "1");
        assert_eq!(rule.min_notional.as_deref(), Some("5"));
    }

    #[test]
    fn parses_okx_linear_usdt_swap() {
        let value = serde_json::json!({
            "code": "0",
            "msg": "",
            "data": [{
                "instId": "BTC-USDT-SWAP",
                "ctType": "linear",
                "settleCcy": "USDT",
                "state": "live",
                "ctVal": "0.01",
                "ctMult": "1",
                "lotSz": "0.01",
                "minSz": "0.01",
                "tickSz": "0.1"
            }, {
                "instId": "FIL-USDT-SWAP",
                "ctType": "linear",
                "settleCcy": "USDT",
                "state": "live",
                "ctVal": "0.1",
                "ctMult": "1",
                "lotSz": "1",
                "minSz": "1",
                "tickSz": "0.001"
            }, {
                "instId": "ETH-USDT-SWAP",
                "ctType": "inverse",
                "settleCcy": "USDT",
                "state": "live",
                "ctVal": "0.1",
                "ctMult": "1",
                "lotSz": "1",
                "minSz": "1",
                "tickSz": "0.01"
            }]
        });
        let symbols = parse_okx_futures(&value).unwrap();
        assert!(!symbols.contains_key("ETHUSDT"));
        let rule = symbols.get("BTCUSDT").unwrap();
        assert_eq!(rule.min_notional, None);
        assert_eq!(rule.contract_multiplier.as_deref(), Some("0.01"));
        assert_eq!(rule.min_qty, "0.01");
        assert_eq!(
            symbols["FILUSDT"].contract_multiplier.as_deref(),
            Some("0.1")
        );
        assert_eq!(symbols["FILUSDT"].min_notional, None);
    }

    #[test]
    fn parses_binance_coin_futures_contract_size() {
        let value = serde_json::json!({
            "symbols": [{
                "symbol": "BTCUSD_PERP",
                "contractType": "PERPETUAL",
                "contractStatus": "TRADING",
                "baseAsset": "BTC",
                "quoteAsset": "USD",
                "contractSize": 100,
                "filters": [
                    {"filterType": "PRICE_FILTER", "tickSize": "0.1"},
                    {"filterType": "LOT_SIZE", "minQty": "1", "stepSize": "1"}
                ]
            }, {
                "symbol": "BTCUSD_261225",
                "contractType": "CURRENT_QUARTER",
                "contractStatus": "TRADING"
            }]
        });
        let symbols = parse_binance(&value, "contractStatus", true).unwrap();
        assert_eq!(symbols.len(), 1);
        assert!(!symbols.contains_key("BTCUSD_PERP"));
        assert_eq!(
            symbols["BTCUSD"].contract_multiplier.as_deref(),
            Some("100")
        );
    }

    #[test]
    fn rejects_non_positive_rule_values() {
        let snapshot = MarketRulesSnapshot {
            venue: "binance-futures".to_string(),
            execution_backend: "native".into(),
            portfolio_id: None,
            fetched_at_us: 1,
            symbols: BTreeMap::from([(
                "BTCUSDT".to_string(),
                MarketRule {
                    status: "TRADING".to_string(),
                    base_asset: "BTC".to_string(),
                    quote_asset: "USDT".to_string(),
                    price_tick: "0".to_string(),
                    qty_step: "0.001".to_string(),
                    min_qty: "0.001".to_string(),
                    min_notional: Some("5".to_string()),
                    contract_multiplier: Some("1".to_string()),
                },
            )]),
        };
        assert!(snapshot.validate().is_err());
    }

    #[test]
    fn wire_contract_has_one_unversioned_shape() {
        let snapshot = MarketRulesSnapshot {
            venue: "binance-futures".to_string(),
            execution_backend: "native".into(),
            portfolio_id: None,
            fetched_at_us: 1,
            symbols: BTreeMap::from([(
                "BTCUSDT".to_string(),
                MarketRule {
                    status: "TRADING".to_string(),
                    base_asset: "BTC".to_string(),
                    quote_asset: "USDT".to_string(),
                    price_tick: "0.1".to_string(),
                    qty_step: "0.001".to_string(),
                    min_qty: "0.001".to_string(),
                    min_notional: Some("5".to_string()),
                    contract_multiplier: Some("1".to_string()),
                },
            )]),
        };
        let value = serde_json::to_value(snapshot).unwrap();
        let fields = value
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        assert_eq!(
            fields,
            BTreeSet::from([
                "execution_backend".to_string(),
                "portfolio_id".to_string(),
                "fetched_at_us".to_string(),
                "symbols".to_string(),
                "venue".to_string(),
            ])
        );
    }
}

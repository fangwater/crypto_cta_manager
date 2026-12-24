//! Prepare the entire host publication before dispatch. The Redis mutex also
//! covers the read set, compare-and-commit and confirmation, not just the writes.
use super::*;
use std::collections::BTreeSet;

pub(crate) struct StrategyWrite<'a> {
    pub source: &'a SourceConfig,
    pub strategy_name: &'a str,
    pub order_parameters: &'a OrderParameters,
    pub symbol_order_parameters: &'a BTreeMap<String, OrderParameters>,
    pub targets: &'a BTreeMap<String, TargetPosition>,
    pub projection: Option<&'a crate::target_proxy::TargetProjection>,
    /// Publication-scoped duration. Futures markets run Paced TWAP over it;
    /// cash markets have no contract CDF and keep their bound templates.
    pub paced_twap_minutes: Option<i32>,
}

fn paced_over(parameters: &OrderParameters, minutes: i32) -> OrderParameters {
    OrderParameters {
        algorithm: ExecutionAlgorithm::PacedTwap,
        twap_minutes: minutes,
        ..parameters.clone()
    }
}

impl StrategyWrite<'_> {
    fn validate(&self, markets: &[String]) -> Result<()> {
        let Self {
            source,
            strategy_name,
            order_parameters,
            symbol_order_parameters,
            targets,
            ..
        } = *self;
        crate::order_config::validate_runtime_strategy_name(strategy_name)
            .map_err(anyhow::Error::msg)?;
        order_parameters.validate().map_err(anyhow::Error::msg)?;
        crate::strategy_catalog::validate_paced_twap_minutes(self.paced_twap_minutes)
            .map_err(anyhow::Error::msg)?;
        crate::exec_routing::validate_dynamic_paced(self.paced_twap_minutes, order_parameters)?;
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
        for symbol in targets.keys().chain(symbol_order_parameters.keys()) {
            let market = crate::exec_routing::symbol_market(&source.venue, symbol)?;
            anyhow::ensure!(
                markets.iter().any(|venue| venue == market),
                "source {} does not support {market}",
                source.id
            );
        }

        Ok(())
    }

    fn encode(&self, venue: &str, updated_at_us: i64) -> Result<String> {
        let family = self.order_parameters.algorithm.family();
        let minutes = self
            .paced_twap_minutes
            .filter(|_| !venue.ends_with("-margin"));
        let belongs = |symbol: &str| {
            crate::exec_routing::symbol_market(&self.source.venue, symbol)
                .is_ok_and(|market| market == venue)
        };
        let mut runtime_targets = filter_runtime_target_signals(
            self.order_parameters,
            self.symbol_order_parameters,
            self.targets,
        );
        runtime_targets.retain(|symbol, _| belongs(symbol));
        let symbol_order_parameters = self
            .symbol_order_parameters
            .iter()
            .filter(|(symbol, _)| belongs(symbol))
            .map(|(symbol, p)| {
                let selected = minutes.map_or_else(|| p.clone(), |m| paced_over(p, m));
                (symbol.clone(), selected)
            })
            .collect::<BTreeMap<_, _>>();
        // The cash namespace must also get an empty replacement to retire old targets.
        let market_base;
        let order_parameters = if let Some(minutes) = minutes {
            market_base = paced_over(self.order_parameters, minutes);
            &market_base
        } else if venue.ends_with("-margin")
            && self.order_parameters.algorithm == ExecutionAlgorithm::PacedTwap
        {
            market_base = OrderParameters {
                algorithm: ExecutionAlgorithm::Batch,
                ..self.order_parameters.clone()
            };
            &market_base
        } else {
            self.order_parameters
        };
        let symbol_overrides = symbol_order_parameters
            .iter()
            .filter_map(|(symbol, selected)| match family {
                ExecutionFamily::BatchExec => {
                    let value = OrderParameterOverrides::from_templates(order_parameters, selected);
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
                grid: (order_parameters.algorithm == ExecutionAlgorithm::Grid)
                    .then_some(&order_parameters.grid),
                twap_minutes: (order_parameters.algorithm == ExecutionAlgorithm::PacedTwap)
                    .then_some(order_parameters.twap_minutes),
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
                maker_recenter_trigger_bps: order_parameters.chase.maker_recenter_trigger_bps,
                maker_amend_cooldown_ms: order_parameters.chase.maker_amend_cooldown_ms,
                maker_timeout_sec: order_parameters.chase.maker_timeout_sec,
                target_tolerance_usdt: order_parameters.chase.target_tolerance_usdt,
                strategy_order_rate_limit_per_min: order_parameters
                    .chase
                    .strategy_order_rate_limit_per_min,
                strategy_order_rate_limit_10s: order_parameters.chase.strategy_order_rate_limit_10s,
                symbol_overrides: &chase_symbol_overrides,
                targets: &runtime_targets,
                updated_at_us,
            }),
        }
        .context("failed to encode Exec Redis payload")?;
        Ok(encoded)
    }
}

pub(crate) struct Publication<'a> {
    writes: Vec<StrategyWrite<'a>>,
    scopes: Vec<Scope>,
    read_keys: BTreeSet<String>,
}

struct Scope {
    write: usize,
    venue: String,
    config: String,
    active: String,
    removed: String,
    opposite: String,
    switch: String,
    switches: String,
}

impl<'a> Publication<'a> {
    // Private to RedisRuntime: only the dedicated reserve publisher can bypass
    // the additional ordinary CTA validation in prepare_publication.
    pub(super) fn prepare(writes: Vec<StrategyWrite<'a>>) -> Result<Self> {
        anyhow::ensure!(!writes.is_empty(), "empty Exec publication");
        let mut markets = BTreeMap::new();
        let mut bindings = BTreeSet::new();
        let mut scopes = Vec::new();
        let mut read_keys = BTreeSet::new();
        for (write, task) in writes.iter().enumerate() {
            let name = task.strategy_name;
            let id = task.source.id.as_str();
            anyhow::ensure!(
                bindings.insert((id, name)),
                "duplicate Exec binding: {id}/{name}"
            );
            if !markets.contains_key(id) {
                markets.insert(id, crate::exec_routing::markets(task.source)?);
            }
            task.validate(&markets[id])?;
            let family = task.order_parameters.algorithm.family();
            for venue in &markets[id] {
                let prefix = format!("{id}:{venue}");
                let base = format!("{prefix}:{}", family.redis_namespace());
                let scope = Scope {
                    write,
                    venue: venue.clone(),
                    config: format!("{base}:{name}"),
                    active: format!("{base}:strategy_names"),
                    removed: format!("{base}:removed_strategy_names"),
                    opposite: format!(
                        "{prefix}:{}:strategy_names",
                        family.opposite().redis_namespace()
                    ),
                    switch: format!("{prefix}:exec_switch:{name}"),
                    switches: format!("{prefix}:exec_switch:strategy_names"),
                };
                read_keys.extend(
                    [
                        &scope.config,
                        &scope.active,
                        &scope.removed,
                        &scope.opposite,
                        &scope.switch,
                        &scope.switches,
                    ]
                    .into_iter()
                    .cloned(),
                );
                scopes.push(scope);
            }
        }
        // Each key can be written at most once. Stay below Redis Lua's unpack
        // stack limit (two arguments per MSET key), before accepting any target.
        anyhow::ensure!(
            read_keys.len() <= 3500,
            "too many Exec keys; reduce the publication size"
        );
        Ok(Self {
            writes,
            scopes,
            read_keys,
        })
    }

    async fn commit(&self, connection: &mut ConnectionManager) -> Result<Vec<OrderStrategyView>> {
        // GET (rather than MGET) fails closed on an unexpected Redis value type.
        let mut read = redis::pipe();
        read.atomic();
        for key in &self.read_keys {
            read.get(key);
        }
        let values: Vec<Option<String>> = read
            .query_async(connection)
            .await
            .context("failed to read Exec publication snapshot")?;
        anyhow::ensure!(
            values.len() == self.read_keys.len(),
            "incomplete Exec publication snapshot"
        );
        let snapshot: BTreeMap<_, _> = self.read_keys.iter().zip(values).collect();
        let mut indexes = BTreeMap::new();
        let mut previous = None;
        for scope in &self.scopes {
            let current = load_stored_config(snapshot[&scope.config].clone())?;
            let version = current
                .as_ref()
                .and_then(|v| v.get("updated_at_us"))
                .and_then(serde_json::Value::as_i64);
            previous = previous.max(version);
            for key in [
                &scope.active,
                &scope.opposite,
                &scope.removed,
                &scope.switches,
            ] {
                if !indexes.contains_key(key) {
                    let names =
                        decode_strategy_names(snapshot[key].clone(), "Exec strategy index")?;
                    indexes.insert(key, names.into_iter().collect::<BTreeSet<_>>());
                }
            }
        }
        let updated_at_us = next_updated_at_us(previous);
        anyhow::ensure!(
            previous.is_none_or(|ts| ts < updated_at_us),
            "Exec publication version exhausted"
        );
        let mut views: Vec<_> = self
            .writes
            .iter()
            .map(|task| OrderStrategyView {
                source_id: task.source.id.clone(),
                strategy_name: task.strategy_name.to_owned(),
                order_parameters: task.paced_twap_minutes.map_or_else(
                    || task.order_parameters.clone(),
                    |minutes| paced_over(task.order_parameters, minutes),
                ),
                symbol_overrides: BTreeMap::new(),
                updated_at_us: Some(updated_at_us),
                target_count: task.targets.len(),
                nonzero_target_count: task
                    .targets
                    .values()
                    .filter(|target| target.qty != 0.)
                    .count(),
            })
            .collect();
        let mut changes = BTreeMap::new();
        let mut dirty = BTreeSet::new();
        for scope in &self.scopes {
            let task = &self.writes[scope.write];
            let name = task.strategy_name;
            anyhow::ensure!(
                !indexes[&scope.removed].contains(name),
                "strategy removal already requested: {name}"
            );
            let switching = indexes[&scope.opposite].contains(name);
            let family = task.order_parameters.algorithm.family();
            let existing = snapshot[&scope.switch]
                .as_deref()
                .map(serde_json::from_str::<StoredExecAlgorithmSwitch>)
                .transpose()
                .context("Exec algorithm switch is invalid JSON")?;
            let in_progress = existing.as_ref().filter(|s| s.state != "completed");
            if let Some(s) = in_progress {
                anyhow::ensure!(
                    s.from_family == family.opposite().redis_namespace()
                        && s.to_family == family.redis_namespace(),
                    "algorithm switch already in progress for {name}: {} -> {} ({})",
                    s.from_family,
                    s.to_family,
                    s.state
                );
            }
            if switching {
                anyhow::ensure!(
                    !indexes[&scope.active].contains(name),
                    "strategy {name} is active in both execution families; resolve the duplicate ownership before switching"
                );
                if in_progress.is_none() {
                    indexes
                        .get_mut(&scope.switches)
                        .unwrap()
                        .insert(name.to_owned());
                    dirty.insert(&scope.switches);
                    let request = StoredExecAlgorithmSwitch {
                        from_family: family.opposite().redis_namespace().to_string(),
                        to_family: family.redis_namespace().to_string(),
                        state: "requested".to_string(),
                        requested_at_us: updated_at_us,
                        updated_at_us,
                        positions: BTreeMap::new(),
                        inverse_notionals: BTreeMap::new(),
                    };
                    changes.insert(&scope.switch, serde_json::to_string(&request)?);
                }
            } else if indexes
                .get_mut(&scope.active)
                .unwrap()
                .insert(name.to_owned())
            {
                dirty.insert(&scope.active);
            }
            let encoded = task.encode(&scope.venue, updated_at_us)?;
            let expected: serde_json::Value = serde_json::from_str(&encoded)?;
            if let Some(overrides) = expected
                .get("symbol_overrides")
                .and_then(serde_json::Value::as_object)
            {
                views[scope.write]
                    .symbol_overrides
                    .extend(overrides.clone());
            }
            changes.insert(&scope.config, encoded);
        }
        for key in dirty {
            changes.insert(key, serde_json::to_string(&indexes[key])?);
        }
        for task in &self.writes {
            if let Some(projection) = task.projection {
                projection.ensure_fresh(next_updated_at_us(None))?;
            }
        }
        commit_snapshot(connection, &snapshot, &changes).await?;
        Ok(views)
    }
}

// Exec can concurrently complete a family switch. Check all original bytes,
// including the indexes we did not change, before the single mutating command.
// Compare bytes rather than Lua JSON numbers (quantities and microseconds).
// All values are nonempty JSON; an empty argument denotes absent/no change.
const COMMIT: &str = r#"
local writes = {}
for i,key in ipairs(KEYS) do
    local current = redis.call('GET',key)
    if current == '' or (current or '') ~= ARGV[2*i-1] then return 0 end
    local new = ARGV[2*i]
    if new ~= '' then
        writes[#writes+1] = key
        writes[#writes+1] = new
    end
end
redis.call('MSET',unpack(writes))
for i,key in ipairs(KEYS) do
    local expected = ARGV[2*i]
    if expected == '' then expected = ARGV[2*i-1] end
    if (redis.call('GET',key) or '') ~= expected then return -1 end
end
return 1
"#;

async fn commit_snapshot(
    connection: &mut ConnectionManager,
    snapshot: &BTreeMap<&String, Option<String>>,
    changes: &BTreeMap<&String, String>,
) -> Result<()> {
    let mut cmd = redis::cmd("EVAL");
    cmd.arg(COMMIT).arg(snapshot.len());
    for key in snapshot.keys() {
        cmd.arg(*key);
    }
    for (key, value) in snapshot {
        cmd.arg(value.as_deref().unwrap_or_default())
            .arg(changes.get(key).map(String::as_str).unwrap_or_default());
    }
    match cmd
        .query_async::<i64>(connection)
        .await
        .context("failed to commit Exec Redis write")?
    {
        1 => Ok(()),
        0 => bail!("Exec Redis state changed during publication; no targets written"),
        _ => bail!("Redis write confirmation mismatch"),
    }
}

impl RedisRuntime {
    pub(crate) fn prepare_publication<'a>(
        &self,
        writes: Vec<StrategyWrite<'a>>,
    ) -> Result<Publication<'a>> {
        for task in &writes {
            validate_strategy_name(task.strategy_name).map_err(anyhow::Error::msg)?;
            self.validate_cta_targets(&task.source.id, task.targets)?;
        }
        Publication::prepare(writes)
    }

    pub(crate) async fn publish_prepared(
        &self,
        publication: Publication<'_>,
    ) -> Result<Vec<OrderStrategyView>> {
        let (mut inner, deadline) = self.lock_for_request().await?;
        let stored = tokio::time::timeout_at(deadline, async {
            let connection = inner.connection(&self.settings).await?;
            publication.commit(connection).await
        })
        .await;
        match stored {
            Ok(Ok(views)) => Ok(views),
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_minutes_pace_futures_and_leave_cash_on_its_template() {
        let config: crate::config::AppConfig =
            toml::from_str(include_str!("../../config/cta-manager.example.toml")).unwrap();
        let mut source = config.sources[0].clone();
        source.venue = "okex-futures".into();
        source.env_path = None;
        let base = OrderParameters {
            algorithm: ExecutionAlgorithm::Grid,
            ..Default::default()
        };
        let overrides = BTreeMap::from([
            ("BTCUSDT".to_string(), OrderParameters::default()),
            ("ETH".to_string(), OrderParameters::default()),
        ]);
        let targets = ["BTC", "ETH", "BTCUSDT", "ETHUSDT"]
            .map(|symbol| (symbol.to_string(), TargetPosition::new(1., -1).unwrap()))
            .into();
        let mut write = StrategyWrite {
            source: &source,
            strategy_name: "dynamic",
            order_parameters: &base,
            symbol_order_parameters: &overrides,
            targets: &targets,
            projection: None,
            paced_twap_minutes: Some(37),
        };
        let encode = |write: &StrategyWrite<'_>, venue| -> serde_json::Value {
            serde_json::from_str(&write.encode(venue, 7).unwrap()).unwrap()
        };
        let futures = encode(&write, "okex-futures");
        assert_eq!(futures["algorithm"], "paced_twap");
        assert_eq!(futures["twap_minutes"], 37);
        assert!(futures["symbol_overrides"]["BTCUSDT"]["algorithm"].is_null());
        assert_eq!(futures["targets"]["BTCUSDT"]["signal"], -1);
        let cash = encode(&write, "okex-margin");
        write.paced_twap_minutes = None;
        assert_eq!(cash, encode(&write, "okex-margin"));
        assert_eq!(cash["algorithm"], "grid");
        let template = encode(&write, "okex-futures");
        assert_eq!(template["algorithm"], "grid");
        assert!(template.get("twap_minutes").is_none());
        for minutes in [0, 61, -1] {
            assert!(crate::strategy_catalog::validate_paced_twap_minutes(Some(minutes)).is_err());
        }
        let chase = OrderParameters {
            algorithm: ExecutionAlgorithm::Chase,
            ..Default::default()
        };
        assert!(crate::exec_routing::validate_dynamic_paced(Some(5), &chase).is_err());
        assert!(crate::exec_routing::validate_dynamic_paced(None, &chase).is_ok());
    }

    #[tokio::test]
    #[ignore = "requires EXEC_REDIS_TEST_SERVER_BIN pointing to an isolated redis-server binary"]
    async fn batch_guard_never_overwrites_an_index_changed_by_exec() {
        let (_server, runtime, mut control, _) =
            crate::redis_runtime::tests::isolated_redis().await;
        let (mut inner, _) = runtime.lock_for_request().await.unwrap();
        let connection = inner.connection(&runtime.settings).await.unwrap();
        let index = "test:batch_exec:strategy_names".to_string();
        let key = "test:batch_exec:a".to_string();
        let snapshot = BTreeMap::from([(&index, Some("[]".into())), (&key, None)]);
        let changes = BTreeMap::from([(&index, r#"["a"]"#.into()), (&key, "{}".into())]);
        let _: () = control.set(&index, r#"["b"]"#).await.unwrap();
        assert!(
            commit_snapshot(connection, &snapshot, &changes)
                .await
                .is_err()
        );
        assert_eq!(control.get::<_, String>(&index).await.unwrap(), r#"["b"]"#);
        assert!(!control.exists::<_, bool>(&key).await.unwrap());
    }

    #[tokio::test]
    #[ignore = "requires EXEC_REDIS_TEST_SERVER_BIN pointing to an isolated redis-server binary"]
    async fn batch_switches_accumulate_and_pending_or_duplicate_ownership_fails_closed() {
        let (_server, runtime, mut control, source) =
            crate::redis_runtime::tests::isolated_redis().await;
        let base = format!("{}:{}", source.id, source.venue);
        let batch = format!("{base}:batch_exec:strategy_names");
        let chase = format!("{base}:chase_exec:strategy_names");
        let switches = format!("{base}:exec_switch:strategy_names");
        let _: () = control.set(&batch, r#"["a","b"]"#).await.unwrap();
        let params = OrderParameters {
            algorithm: ExecutionAlgorithm::Chase,
            ..Default::default()
        };
        let overrides = BTreeMap::new();
        let targets = BTreeMap::from([("BTCUSDT".into(), TargetPosition::new(1., 0).unwrap())]);
        let plan = || {
            runtime
                .prepare_publication(
                    ["a", "b", "c", "d"]
                        .into_iter()
                        .map(|name| StrategyWrite {
                            source: &source,
                            strategy_name: name,
                            order_parameters: &params,
                            symbol_order_parameters: &overrides,
                            targets: &targets,
                            projection: None,
                            paced_twap_minutes: None,
                        })
                        .collect(),
                )
                .unwrap()
        };
        let views = runtime.publish_prepared(plan()).await.unwrap();
        let ts = views[0].updated_at_us.unwrap();
        assert!(views.iter().all(|v| v.updated_at_us == Some(ts)));
        assert_eq!(
            control.get::<_, String>(&switches).await.unwrap(),
            r#"["a","b"]"#
        );
        assert_eq!(
            control.get::<_, String>(&chase).await.unwrap(),
            r#"["c","d"]"#
        );
        let key = format!("{base}:exec_switch:a");
        let request = control.get::<_, String>(&key).await.unwrap();
        let newer = runtime.publish_prepared(plan()).await.unwrap();
        assert!(newer[0].updated_at_us.unwrap() > ts);
        assert_eq!(control.get::<_, String>(&key).await.unwrap(), request);
        let first = format!("{base}:chase_exec:a");
        let old = control.get::<_, String>(&first).await.unwrap();
        let _: () = control.set(&chase, r#"["b","c","d"]"#).await.unwrap();
        assert!(runtime.publish_prepared(plan()).await.is_err());
        assert_eq!(control.get::<_, String>(&first).await.unwrap(), old);
    }
}

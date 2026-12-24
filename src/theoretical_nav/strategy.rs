//! Query-time TWAP configuration. No current targets or shares enter historical replay.
use super::*;
use crate::order_config::{ExecutionAlgorithm, OrderParameters};
use crate::strategy_catalog::{AccountBinding, OrderStrategy, PositionStrategy};

#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct StrategyWindows(BTreeMap<String, BTreeMap<String, BindingWindow>>);

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct BindingWindow {
    position: String,
    minutes: u32,
    overrides: BTreeMap<String, u32>,
}

#[derive(Debug)]
pub(crate) struct WindowError(pub String);
impl std::fmt::Display for WindowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for WindowError {}

fn named_minutes(name: &str) -> Option<u32> {
    // Only complete duration tokens in the order template name count.
    // Never infer a strategy, user, account or fill from a name.
    let lower = name.to_ascii_lowercase();
    let mut minutes = None;
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        let (digits, scale) = if let Some(n) = token
            .strip_suffix("min")
            .or_else(|| token.strip_suffix('m'))
        {
            (n, 1)
        } else if let Some(n) = token.strip_suffix('h') {
            (n, 60)
        } else {
            continue;
        };
        if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let value = digits.parse::<u32>().ok()?.checked_mul(scale)?;
        if value == 0 || minutes.is_some_and(|previous| previous != value) {
            return None;
        }
        minutes = Some(value);
    }
    minutes
}

fn template_minutes(
    name: &str,
    params: &OrderParameters,
    explicit: &BTreeMap<String, u32>,
) -> Result<u32> {
    let duration = if params.algorithm == ExecutionAlgorithm::PacedTwap {
        u32::try_from(params.twap_minutes).ok()
    } else {
        explicit
            .get(name)
            .copied()
            .or_else(|| (name == "rbf").then_some(5))
            .or_else(|| named_minutes(name))
    };
    duration.filter(|&m| m > 0).ok_or_else(|| {
        WindowError(format!(
            "下单模板 {name} 缺少明确的 TWAP 分钟数，请配置 strategy_twap_minutes"
        ))
        .into()
    })
}

impl StrategyWindows {
    pub(crate) fn resolve<'a>(
        sources: &[String],
        explicit: &BTreeMap<String, u32>,
        bindings: &[AccountBinding],
        orders: &[OrderStrategy],
        position: impl Fn(&str) -> Option<&'a PositionStrategy>,
    ) -> Result<Self> {
        let templates: BTreeMap<_, _> = orders
            .iter()
            .map(|order| (order.strategy_name.as_str(), &order.order_parameters))
            .collect();
        let minutes = |name: &str| -> Result<u32> {
            let params: &OrderParameters = templates.get(name).ok_or_else(|| {
                WindowError(format!(
                    "当前配置缺少下单模板 {name}，无法确定理论 TWAP 分钟数"
                ))
            })?;
            template_minutes(name, params, explicit)
        };
        let mut schedules = Self::default();
        for source in sources {
            let rows = schedules.0.entry(source.clone()).or_default();
            for binding in bindings.iter().filter(|b| b.source_id == *source) {
                let strategy = position(&binding.position_strategy_name)
                    .context("missing position strategy for theoretical NAV")?;
                let overrides = strategy
                    .symbol_order_strategy_overrides
                    .iter()
                    .map(|(symbol, name)| Ok((symbol.clone(), minutes(name)?)))
                    .collect::<Result<_>>()?;
                rows.insert(
                    binding.binding_name.clone(),
                    BindingWindow {
                        position: binding.position_strategy_name.clone(),
                        minutes: minutes(&binding.order_strategy_name)?,
                        overrides,
                    },
                );
            }
        }
        Ok(schedules)
    }

    pub(crate) fn includes(&self, source: &str, binding: &str) -> bool {
        self.0
            .get(source)
            .is_some_and(|rows| rows.contains_key(binding))
    }

    pub(crate) fn sources(&self) -> impl Iterator<Item = &String> {
        self.0.keys()
    }

    pub(crate) fn apply(&self, mut models: ExecutionModels) -> NavPlan {
        for (source, windows) in &self.0 {
            if let Some(model @ (ExecutionModel::Twap5m | ExecutionModel::Vwap3m)) =
                models.get_mut(source)
            {
                let longest = windows
                    .values()
                    .flat_map(|w| std::iter::once(&w.minutes).chain(w.overrides.values()))
                    .max()
                    .copied()
                    .unwrap_or(1);
                *model = ExecutionModel::StrategyTwap(longest);
            }
        }
        NavPlan {
            models,
            windows: self.clone(),
        }
    }
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct NavPlan {
    pub(crate) models: ExecutionModels,
    windows: StrategyWindows,
}

impl From<ExecutionModels> for NavPlan {
    fn from(models: ExecutionModels) -> Self {
        Self {
            models,
            windows: StrategyWindows::default(),
        }
    }
}

impl NavPlan {
    pub(super) fn minutes(
        &self,
        market: &MarketKey,
        binding: &str,
        target: &ArchivedTarget,
    ) -> Option<u32> {
        // A deleted/rebound strategy must never inherit the new owner's parameters.
        let window = self
            .windows
            .0
            .get(&market.0)?
            .get(binding)
            .filter(|w| w.position == target.strategy_name)?;
        Some(target.paced_minutes.unwrap_or_else(|| {
            window
                .overrides
                .get(target.template_symbol.as_ref().unwrap_or(&market.1))
                .copied()
                .unwrap_or(window.minutes)
        }))
    }

    /// Longest schedule any delta of this market can have.
    pub(super) fn overlap_bound(&self, source: &str, paced: u32) -> ExecutionModel {
        match self.models[source] {
            ExecutionModel::StrategyTwap(n) => ExecutionModel::StrategyTwap(n.max(paced)),
            model => model,
        }
    }

    pub(super) fn model(&self, terms: &DeltaTerms) -> Result<ExecutionModel> {
        let source = &terms.market.0;
        let model = self.models[source];
        if !matches!(model, ExecutionModel::StrategyTwap(_)) {
            return Ok(model);
        }
        let minutes = self
            .minutes(&terms.market, &terms.binding_name, &terms.target)
            .ok_or_else(|| {
                WindowError(format!(
                    "账户 {source} 的历史绑定 {} 无匹配的当前下单模板，无法回算 TWAP",
                    terms.binding_name
                ))
            })?;
        Ok(ExecutionModel::StrategyTwap(minutes))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct StrategyNav {
    pub source_id: String,
    pub binding_name: String,
    pub twap_minutes: BTreeSet<usize>,
    /// Current windows for carried holdings only. No execution in this interval.
    pub opening_twap_minutes: BTreeSet<usize>,
    pub points: Vec<TheoreticalNavPoint>,
    /// Filled by the web projection only, outside the theoretical curve cache.
    pub actual_points: Vec<TheoreticalNavPoint>,
    pub actual_unavailable_reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order_config::TargetPosition;
    use crate::position_archive::published_account;

    #[test]
    fn rapidx_override_replaces_three_references_only_for_selected_sources() {
        let config: AppConfig =
            toml::from_str(include_str!("../../config/cta-manager.example.toml")).unwrap();
        let ids = ["rx".to_string()];
        let legacy = BTreeMap::from([(ids[0].clone(), ExecutionModel::Vwap3m)]);
        let refs = |models: &ExecutionModels| {
            crate::theoretical_execution::references_for_models(&config, models)
        };
        assert_eq!(refs(&legacy).len(), 3);
        let windows = StrategyWindows::resolve(&ids, &BTreeMap::new(), &[], &[], |_| None).unwrap();
        let mut plan = windows.apply(legacy.clone());
        assert_eq!(refs(&plan.models).len(), 1);
        plan.models.insert("other".into(), ExecutionModel::Vwap3m);
        assert_eq!(refs(&plan.models).len(), 3);
        crate::theoretical_execution::select_reference(
            &mut plan.models,
            ExecutionModel::InstantTaker,
        );
        assert!(matches!(plan.models["rx"], ExecutionModel::StrategyTwap(_)));
        assert_eq!(plan.models["other"], ExecutionModel::InstantTaker);
        assert_eq!(
            StrategyWindows::default().apply(legacy.clone()).models,
            legacy
        );
    }

    #[test]
    fn duration_precedence_and_unambiguous_names() {
        let explicit = crate::config::DashboardConfig::default().strategy_twap_minutes;
        let order = OrderParameters::default();
        for (name, expected) in [
            ("1h_attemp4_h45_o2", 60),
            ("44min_attemp4_h45_o2", 44),
            ("5min_attemp4_h45_o2", 5),
            ("test_12M", 12),
            ("rbf", 5),
        ] {
            assert_eq!(template_minutes(name, &order, &explicit).unwrap(), expected);
        }
        for name in ["unconfigured", "h45_o2", "1h_12m", "0min", "12mish"] {
            assert!(template_minutes(name, &order, &explicit).is_err());
        }
        let map = BTreeMap::from([("paced_twap_12m".into(), 15)]);
        assert_eq!(
            template_minutes("paced_twap_12m", &order, &map).unwrap(),
            15
        );
        let paced = OrderParameters {
            algorithm: ExecutionAlgorithm::PacedTwap,
            twap_minutes: 60,
            ..order
        };
        assert_eq!(
            template_minutes("paced_twap_12m", &paced, &map).unwrap(),
            60
        );
        assert_eq!(
            serde_json::to_value(ExecutionModel::StrategyTwap(60)).unwrap(),
            "strategy_twap"
        );
    }

    #[test]
    fn opt_in_preserves_other_sources_and_rejects_a_reused_binding() {
        let windows = StrategyWindows(BTreeMap::from([(
            "selected".into(),
            BTreeMap::from([(
                "alpha".into(),
                BindingWindow {
                    position: "current".into(),
                    minutes: 5,
                    overrides: BTreeMap::from([("BTCUSDT".into(), 60)]),
                },
            )]),
        )]));
        let plan = windows.apply(BTreeMap::from([
            ("selected".into(), ExecutionModel::Twap5m),
            ("other".into(), ExecutionModel::Twap5m),
            ("rx".into(), ExecutionModel::Vwap3m),
        ]));
        assert_eq!(plan.models["other"], ExecutionModel::Twap5m);
        assert_eq!(plan.models["rx"], ExecutionModel::Vwap3m);
        let mut terms = DeltaTerms {
            market: (
                "selected".into(),
                "BTCUSDC".into(),
                "binance-futures".into(),
                Some("alpha".into()),
            ),
            binding_name: "alpha".into(),
            target: ArchivedTarget {
                strategy_name: "current".into(),
                template_symbol: Some("BTCUSDT".into()),
                paced_minutes: None,
                cleared: false,
            },
            fee_bits: None,
            taker_fee_bits: None,
        };
        assert_eq!(
            plan.model(&terms).unwrap(),
            ExecutionModel::StrategyTwap(60)
        );
        terms.target.template_symbol = None;
        assert_eq!(plan.model(&terms).unwrap(), ExecutionModel::StrategyTwap(5));
        // A frozen publication duration wins over the current template, and
        // widens the overlap search without touching other markets.
        terms.target.paced_minutes = Some(37);
        assert_eq!(
            plan.model(&terms).unwrap(),
            ExecutionModel::StrategyTwap(37)
        );
        assert_eq!(
            plan.overlap_bound("selected", 97),
            ExecutionModel::StrategyTwap(97)
        );
        assert_eq!(plan.overlap_bound("other", 97), ExecutionModel::Twap5m);
        terms.target.strategy_name = "former".into();
        assert!(plan.model(&terms).unwrap_err().is::<WindowError>());
    }

    fn fixture() -> (tempfile::TempDir, KlineStore, i64) {
        let dir = tempfile::TempDir::new().unwrap();
        let db = crate::manager_db::ManagerDb::open(dir.path()).unwrap();
        let engine = dir.path().join("engine.toml");
        std::fs::write(&engine, "local_ips = [\"198.51.100.9\"]").unwrap();
        let store = KlineStore::from_db(
            db,
            crate::config::KlineConfig {
                enabled: true,
                local_ip: Some("10.1.1.2".parse().unwrap()),
                public_ip: Some("198.51.100.4".parse().unwrap()),
                trade_engine_configs: vec![engine],
                ..Default::default()
            },
        )
        .unwrap();
        let start = now_us().div_euclid(MINUTE_US) * MINUTE_US - crate::kline::DAY_US;
        let bars = (-1..181)
            .map(|i| {
                let price = 100. + i as f64;
                crate::kline::Kline {
                    open_ts_us: start + i * MINUTE_US,
                    open: price,
                    high: price + 2.,
                    low: price - 1.,
                    close: price + 1.,
                    base_volume: 1.,
                    quote_volume: price,
                    trades: 1,
                }
            })
            .collect::<Vec<_>>();
        store
            .save_page("BTCUSDT", start - MINUTE_US, start + 181 * MINUTE_US, &bars)
            .unwrap();
        (dir, store, start)
    }

    #[tokio::test]
    async fn current_templates_reprice_history_and_split_offsetting_carry() {
        let (_dir, store, start) = fixture();
        let mut config: AppConfig =
            toml::from_str(include_str!("../../config/cta-manager.example.toml")).unwrap();
        let source = config.sources[0].id.clone();
        config
            .dashboard
            .strategy_twap_sources
            .insert(source.clone());
        let archive_dir = tempfile::TempDir::new().unwrap();
        let db = crate::manager_db::ManagerDb::open(archive_dir.path()).unwrap();
        let archive = Arc::new(PositionArchive::open(db).unwrap());
        let mut bindings = Vec::new();
        let mut positions = BTreeMap::new();
        for (name, qty) in [("a", 30.), ("b", -30.)] {
            let strategy = PositionStrategy {
                strategy_name: name.into(),
                targets: BTreeMap::from([(
                    "BTCUSDT".into(),
                    TargetPosition {
                        qty,
                        signal: 0,
                        clear: false,
                    },
                )]),
                updated_at_us: start,
                symbol_order_strategy_overrides: if name == "a" {
                    BTreeMap::from([("BTCUSDT".into(), "paced_twap_12m".into())])
                } else {
                    BTreeMap::new()
                },
                paced_twap_minutes: None,
            };
            let mut account = published_account(&source, name, 2.);
            account.theoretical_fee_rate = Some(0.001);
            archive
                .append(start, &strategy, vec![], vec![account])
                .unwrap();
            bindings.push(AccountBinding {
                source_id: source.clone(),
                binding_name: name.into(),
                position_strategy_name: name.into(),
                order_strategy_name: "5min_batch".into(),
                shares: 99.,
                updated_at_us: start,
            });
            positions.insert(name.to_owned(), strategy);
        }
        let targets = TheoreticalTargetCache::new(Arc::new(config), archive);
        let ids = [source.clone()];
        let plan_for = |duration| {
            let orders = [
                OrderStrategy {
                    strategy_name: "5min_batch".into(),
                    order_parameters: OrderParameters::default(),
                    updated_at_us: start,
                },
                OrderStrategy {
                    strategy_name: "paced_twap_12m".into(),
                    order_parameters: OrderParameters {
                        algorithm: ExecutionAlgorithm::PacedTwap,
                        twap_minutes: duration,
                        ..Default::default()
                    },
                    updated_at_us: start,
                },
            ];
            StrategyWindows::resolve(&ids, &BTreeMap::new(), &bindings, &orders, |name| {
                positions.get(name)
            })
            .unwrap()
            .apply(BTreeMap::from([(source.clone(), ExecutionModel::Twap5m)]))
        };
        let query_with = |duration, offset, end, as_of, policy| {
            let plan = plan_for(duration);
            load_timeline_with_models(
                BTreeMap::new(),
                &targets,
                &store,
                start + offset * MINUTE_US,
                start + end * MINUTE_US,
                &ids,
                100,
                plan,
                start + as_of * MINUTE_US,
                policy,
            )
        };
        let query = |duration, offset, end, as_of| {
            query_with(duration, offset, end, as_of, TimelineWait::Initial)
        };
        let full = query(60, 0, 60, 120).await.unwrap();
        // Refresh an in-window append and compute an uncached curve while a
        // long factual replay owns the normal permit. Compare against a fresh
        // unbounded calculation using the same archives, marks and templates.
        let history = crate::nav::daily::replay_lock_async().await;
        let mut changed = positions["a"].clone();
        changed.updated_at_us = start + 101 * MINUTE_US;
        changed.targets.get_mut("BTCUSDT").unwrap().qty = 31.;
        let mut account = published_account(&source, "a", 2.);
        account.theoretical_fee_rate = Some(0.001);
        targets
            .archive
            .append(changed.updated_at_us, &changed, vec![], vec![account])
            .unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        let recent = tokio::time::timeout_at(
            deadline,
            query_with(60, 0, 105, 170, TimelineWait::QueuedUntil(deadline)),
        )
        .await
        .expect("1D aggregate must not wait on the historical replay")
        .unwrap();
        assert!(
            !recent.loading && !recent.points.is_empty(),
            "{:?}",
            recent.unavailable_reason
        );
        assert_eq!(
            targets.state.lock().unwrap().cursor.unwrap().0,
            changed.updated_at_us
        );
        // A large TWAP still needs the normal budget.
        let queued = query_with(
            61,
            0,
            105,
            170,
            TimelineWait::QueuedUntil(tokio::time::Instant::now()),
        )
        .await
        .unwrap();
        assert!(queued.loading && queued.points.is_empty());
        drop(history);
        let checked = TheoreticalTargetCache::new(targets.config.clone(), targets.archive.clone());
        let plan = plan_for(60);
        let expected = load_timeline_with_models(
            BTreeMap::new(),
            &checked,
            &store,
            start,
            start + 105 * MINUTE_US,
            &ids,
            100,
            plan,
            start + 170 * MINUTE_US,
            TimelineWait::Initial,
        )
        .await
        .unwrap();
        assert_eq!(recent.points, expected.points);
        assert_eq!(recent.strategies, expected.strategies);
        assert_eq!(full.strategies.len(), 2, "{:?}", full.unavailable_reason);
        assert_eq!(full.execution_window_secs, 3600);
        assert_eq!(full.strategies[0].twap_minutes, BTreeSet::from([60]));
        assert_eq!(full.strategies[1].twap_minutes, BTreeSet::from([5]));
        for (i, point) in full.points.iter().enumerate() {
            let a = full.strategies[0].points[i];
            let b = full.strategies[1].points[i];
            assert_eq!((a.ts_us, b.ts_us), (point.ts_us, point.ts_us));
            assert!(
                (a.nav_change_after_fee_quote + b.nav_change_after_fee_quote
                    - point.nav_change_after_fee_quote)
                    .abs()
                    < 1e-9
            );
        }
        // +60 at 129.5 and -60 at 102.0. Neither template shares nor
        // equal strategy weighting can reproduce these contributions.
        let last = full.points.last().unwrap();
        assert_eq!(last.nav_change_before_fee_quote, -1650.);
        assert!((last.estimated_trading_fee_quote - 13.89).abs() < 1e-10);
        assert_eq!(query(60, 0, 60, 120).await.unwrap(), full);
        assert_eq!(
            query(5, 0, 60, 120)
                .await
                .unwrap()
                .points
                .last()
                .unwrap()
                .nav_change_before_fee_quote,
            0.
        );
        let preview = query(60, 0, 60, 59).await.unwrap();
        assert_eq!(preview.latest_point_ts_us, Some(start + 59 * MINUTE_US));
        assert_eq!(preview.provisional_window_count, 1);
        assert_eq!(preview.strategies[0].twap_minutes, BTreeSet::from([60]));
        let estimated = preview.strategies[0].points.last().unwrap();
        // 59 units, at prices 100..158, marked at 159.
        assert!((estimated.estimated_trading_fee_quote - 59. * 129. * 0.001).abs() < 1e-10);
        assert!((estimated.nav_change_before_fee_quote - 59. * 30.).abs() < 1e-10);
        assert_eq!(preview.points, full.points[..preview.points.len()]);
        assert_eq!(query(60, 0, 60, 60).await.unwrap(), full);
        assert_eq!(query(60, 0, 60, 64).await.unwrap(), full);
        let carry = query(60, 62, 70, 160).await.unwrap();
        assert_eq!(carry.strategies.len(), 2);
        assert!(carry.strategies.iter().all(|r| r.twap_minutes.is_empty()));
        assert_eq!(
            carry.strategies[0].opening_twap_minutes,
            BTreeSet::from([60])
        );
        assert_eq!(
            carry.strategies[1].opening_twap_minutes,
            BTreeSet::from([5])
        );
        assert_eq!(
            carry.strategies[0]
                .points
                .last()
                .unwrap()
                .nav_change_after_fee_quote,
            480.
        );
        assert_eq!(
            carry.strategies[1]
                .points
                .last()
                .unwrap()
                .nav_change_after_fee_quote,
            -480.
        );
        assert_eq!(carry.points.last().unwrap().nav_change_after_fee_quote, 0.);
        assert_eq!(store.status().requests, 0);
    }

    #[tokio::test]
    async fn archived_clear_removes_only_completed_strategy_carry_across_tail_and_retention() {
        let mut config: AppConfig =
            toml::from_str(include_str!("../../config/cta-manager.example.toml")).unwrap();
        let id = config.sources[0].id.clone();
        config.dashboard.strategy_twap_sources.insert(id.clone());
        let dir = tempfile::TempDir::new().unwrap();
        let db = crate::manager_db::ManagerDb::open(dir.path()).unwrap();
        let archive = Arc::new(PositionArchive::open(db).unwrap());
        let cache = TheoreticalTargetCache::new(Arc::new(config), archive);
        let at = |i: i64| (1000 + i) * MINUTE_US;
        let ingest = |state: &mut TargetCacheState, i, qty| {
            let strategy = PositionStrategy {
                strategy_name: "p".into(),
                targets: BTreeMap::from([(
                    "BTCUSDT".into(),
                    TargetPosition {
                        qty,
                        signal: 0,
                        clear: false,
                    },
                )]),
                symbol_order_strategy_overrides: Default::default(),
                paced_twap_minutes: None,
                updated_at_us: at(i),
            };
            let mut account = published_account(&id, "a", if qty == 0. { 0. } else { 1. });
            account.theoretical_fee_rate = Some(0.);
            if i == 0 {
                account.target_projection = Some(serde_json::from_value(serde_json::json!({
                    "rules_fetched_at_us": 1, "targets": strategy.targets,
                    "matched": {"BTCUSDC": {"symbol": "BTCUSDT", "source_contract_multiplier": 1,
                        "target_contract_multiplier": 1, "quantity_multiplier": 1}},
                    "filtered": {}
                })).unwrap());
            }
            let msg = PositionUpdateMsg::from_strategy(at(i), 0, strategy, vec![], vec![account]);
            ingest_target(&cache.config, state, &msg).unwrap();
        };
        let legacy = BTreeMap::from([(id.clone(), ExecutionModel::Twap5m)]);
        let plan = StrategyWindows(BTreeMap::from([(
            id.clone(),
            BTreeMap::from([(
                "a".into(),
                BindingWindow {
                    position: "p".into(),
                    minutes: 5,
                    overrides: Default::default(),
                },
            )]),
        )]))
        .apply(legacy.clone());
        let ids = [id.clone()];
        let read = |from, to, model| {
            cache.ready_inputs(
                Default::default(),
                at(to),
                &ids,
                None,
                Some(at(from)),
                None,
                model,
                TimelineWait::Initial,
            )
        };
        {
            let mut state = cache.state.lock().unwrap();
            ingest(&mut state, 0, 1e9);
            ingest(&mut state, 10, 0.1);
            let mut tail = TargetCacheState {
                latest: state.latest.clone(),
                ..Default::default()
            };
            ingest(&mut tail, 20, 0.);
            state.tail_deltas = tail.deltas;
            state.tail_markets = tail.markets;
        }
        cache.ready.store(true, Ordering::Release);
        // A future zero must not erase the historical holding or a partial close.
        assert_eq!(
            read(16, 19, plan.clone())
                .await
                .unwrap()
                .unwrap()
                .carry
                .len(),
            1
        );
        {
            let partial = read(23, 26, plan.clone()).await.unwrap().unwrap();
            assert_eq!(partial.carry.len(), 1);
            assert_eq!(partial.deltas.len(), 1);
        }
        // The historical sum has a real rounding error above the usual epsilon.
        let residue = 1e9_f64 + (0.1 - 1e9) - 0.1;
        assert!(residue.abs() > ZERO_EPSILON);
        assert_eq!(
            read(27, 28, legacy.into())
                .await
                .unwrap()
                .unwrap()
                .carry
                .values()
                .next(),
            Some(&residue)
        );
        assert!(
            read(27, 28, plan.clone())
                .await
                .unwrap()
                .unwrap()
                .carry
                .is_empty()
        );
        {
            let mut state = cache.state.lock().unwrap();
            state.tail_markets.clear();
            state.tail_deltas.clear();
            ingest(&mut state, 20, 0.);
            state.retire_before((at(21), 0)).unwrap();
            assert!(state.delta_terms.is_empty());
        }
        assert!(
            read(27, 28, plan.clone())
                .await
                .unwrap()
                .unwrap()
                .carry
                .is_empty()
        );
        // Another binding's long duration can leave this completed clear
        // inside the conservative scan range.
        let mut slow = plan.clone();
        *slow.models.values_mut().next().unwrap() = ExecutionModel::StrategyTwap(60);
        {
            let mut state = cache.state.lock().unwrap();
            *state = TargetCacheState::default();
            ingest(&mut state, 0, 1e9);
            ingest(&mut state, 10, 0.1);
            ingest(&mut state, 20, 0.);
            ingest(&mut state, 30, 1e-10);
        }
        assert!(
            read(27, 28, slow.clone())
                .await
                .unwrap()
                .unwrap()
                .carry
                .is_empty()
        );
        // An earlier mapped 60-minute order still overlaps the start, so
        // the completed five-minute clear must remain in the signed sum.
        {
            let mut crossed = slow.clone();
            crossed
                .windows
                .0
                .get_mut(&id)
                .unwrap()
                .get_mut("a")
                .unwrap()
                .overrides
                .insert("BTCUSDC".into(), 60);
            let partial = read(27, 28, crossed).await.unwrap().unwrap();
            assert_eq!(partial.deltas.len(), 1);
            assert_eq!(
                partial.deltas[0].execution_model,
                ExecutionModel::StrategyTwap(60)
            );
            assert_eq!(partial.carry.values().next(), Some(&-1e9));
        }
        for model in [slow, plan.clone()] {
            let reopened = read(36, 37, model).await.unwrap().unwrap();
            assert_eq!(reopened.carry.len(), 1);
            assert!((reopened.carry.values().next().unwrap() - 1e-10).abs() < 1e-20);
        }
        cache
            .state
            .lock()
            .unwrap()
            .retire_before((at(21), 0))
            .unwrap();
        let reopened = read(36, 37, plan).await.unwrap().unwrap();
        assert!((reopened.carry.values().next().unwrap() - 1e-10).abs() < 1e-20);
    }

    #[test]
    #[ignore = "release performance probe"]
    fn agg_trade_theoretical_benchmark() {
        let (_dir, store, start) = fixture();
        let root = tempfile::tempdir().unwrap();
        let db = crate::manager_db::ManagerDb::open(root.path()).unwrap();
        for minutes in [5, 60] {
            for n in [16, 256, 1024] {
                let rows = (0..n)
                    .map(|i| VirtualDelta {
                        execution_model: ExecutionModel::StrategyTwap(minutes),
                        source_id: "a".into(),
                        binding_name: "a".into(),
                        strategy_name: "a".into(),
                        symbol: "BTCUSDT".into(),
                        venue: "binance-futures".into(),
                        received_at_us: start + (i * 60 / n) * MINUTE_US,
                        seq: i as u32,
                        delta_qty: if i % 2 == 0 { 60. } else { -60. },
                        fee_rate: 0.0002,
                        archived_taker_fee_rate: None,
                        legacy_fee: false,
                        target_signal: 0,
                    })
                    .collect::<Vec<_>>();
                let run = |disk, blocks: bool| {
                    let cache = if disk {
                        contributions::Cache::new(BTreeSet::from(["a".into()]), db.clone())
                    } else {
                        Default::default()
                    };
                    let mut curve = TheoreticalNavTimeline::default();
                    let timer = std::time::Instant::now();
                    replay_timeline(
                        &rows,
                        Default::default(),
                        None,
                        &store,
                        start,
                        start + 120 * MINUTE_US,
                        200,
                        start + 120 * MINUTE_US,
                        false,
                        blocks.then_some(&cache),
                        &mut curve,
                    )
                    .unwrap();
                    (
                        curve,
                        timer.elapsed(),
                        cache.disk_hits.load(Ordering::Relaxed),
                    )
                };
                run(false, false);
                let (raw, a, _) = run(false, false);
                let (first, b, _) = run(true, true);
                let mut times = (0..7)
                    .map(|_| {
                        let (again, c, hits) = run(true, true);
                        assert_eq!(raw, again);
                        (c, hits)
                    })
                    .collect::<Vec<_>>();
                times.sort();
                let (c, hits) = times[3];
                assert_eq!(raw, first);

                eprintln!(
                    "{minutes}m {n} overlapping TWAP signals raw={a:?} populate={b:?} cached={c:?} hits={hits}"
                );
            }
        }
    }

    #[test]
    fn agg_trade_persists_exact_theory_and_rejects_changed_inputs() {
        let (_dir, store, start) = fixture();
        let root = tempfile::tempdir().unwrap();
        let mut rows = (0..64)
            .map(|i| VirtualDelta {
                execution_model: ExecutionModel::StrategyTwap(60),
                source_id: "one".into(),
                binding_name: "one-a".into(),
                strategy_name: "a".into(),
                symbol: "BTCUSDT".into(),
                venue: "binance-futures".into(),
                received_at_us: start + i * MINUTE_US / 4,
                seq: 0,
                delta_qty: if i % 2 == 0 { 60. } else { -45. },
                fee_rate: 0.0002,
                archived_taker_fee_rate: None,
                legacy_fee: false,
                target_signal: 0,
            })
            .collect::<Vec<_>>();
        let check = |deltas: &[VirtualDelta]| {
            let db = crate::manager_db::ManagerDb::open(root.path()).unwrap();
            let cache = contributions::Cache::new(BTreeSet::from(["one".into()]), db);
            let run = |memo| {
                let mut curve = TheoreticalNavTimeline::default();
                replay_timeline(
                    deltas,
                    Default::default(),
                    None,
                    &store,
                    start,
                    start + 80 * MINUTE_US,
                    100,
                    start + 80 * MINUTE_US,
                    false,
                    memo,
                    &mut curve,
                )
                .unwrap();
                assert!(!curve.points.is_empty());
                curve
            };
            assert_eq!(run(Some(&cache)), run(None));
            cache.disk_hits.load(Ordering::Relaxed)
        };
        assert_eq!(check(&rows), 0);
        assert!(check(&rows) > 0);
        rows[0].fee_rate = -0.0001;
        assert_eq!(check(&rows), 0);
        rows[0].execution_model = ExecutionModel::StrategyTwap(5);
        assert_eq!(check(&rows), 0);
        for row in &mut rows {
            row.source_id = "other".into();
        }
        assert_eq!(check(&rows), 0);
    }

    #[test]
    fn shared_blocks_match_full_fifo_across_accounts_rolls_and_revisions() {
        let (_dir, store, start) = fixture();
        let cache = contributions::Cache::default();
        let make = |i: i64, qty: f64| VirtualDelta {
            execution_model: ExecutionModel::StrategyTwap(60),
            source_id: "one".into(),
            binding_name: "one-a".into(),
            strategy_name: "alpha".into(),
            symbol: "BTCUSDT".into(),
            venue: "binance-futures".into(),
            received_at_us: start + i * MINUTE_US,
            seq: 0,
            delta_qty: qty,
            fee_rate: 0.001,
            archived_taker_fee_rate: None,
            legacy_fee: false,
            target_signal: 0,
        };
        let compare = |deltas: &[VirtualDelta], from: i64, elapsed: i64| {
            let before = cache.hits.load(Ordering::Relaxed);
            let run = |memo| {
                let mut curve = TheoreticalNavTimeline::default();
                replay_timeline(
                    deltas,
                    Default::default(),
                    None,
                    &store,
                    start + from * MINUTE_US,
                    start + elapsed * MINUTE_US,
                    58,
                    start + elapsed * MINUTE_US,
                    false,
                    memo,
                    &mut curve,
                )
                .unwrap();
                assert!(!curve.points.is_empty());
                curve
            };
            assert_eq!(run(Some(&cache)), run(None));
            cache.hits.load(Ordering::Relaxed) - before
        };
        let mut rows = vec![make(5, 60.), make(20, -15.), make(115, 60.)];
        assert_eq!(compare(&rows, 0, 174), 0);
        for d in &mut rows {
            d.source_id = "two".into();
            d.binding_name = "second".into();
            d.delta_qty *= 2.;
        }
        assert!(compare(&rows, 0, 174) > 0);
        assert!(compare(&rows, 0, 175) > 0);
        assert!(compare(&rows, 1, 175) > 0);
        rows[1].fee_rate = -0.0002;
        compare(&rows, 1, 175);
        rows[1].delta_qty = -29.5;
        rows[1].execution_model = ExecutionModel::StrategyTwap(5);
        compare(&rows, 1, 175);
        rows.insert(2, make(36, 1e-12));
        compare(&rows, 1, 175);
        let t = start + 45 * MINUTE_US;
        let mut bar = store.get("BTCUSDT", t).unwrap().unwrap();
        bar.quote_volume = 0.;
        bar.base_volume = 0.;
        bar.trades = 0;
        store
            .save_page("BTCUSDT", t, t + MINUTE_US, &[bar])
            .unwrap();
        compare(&rows, 1, 175);
    }

    fn compare_sweep(count: usize) {
        let (_dir, store, start) = fixture();
        let mut bar = store
            .get("BTCUSDT", start + 55 * MINUTE_US)
            .unwrap()
            .unwrap();
        let model = ExecutionModel::StrategyTwap(60);
        assert_eq!(
            store
                .window_prices("BTCUSDT", start, model)
                .unwrap()
                .unwrap()
                .priced_sample_count(),
            60
        );
        bar.quote_volume = 0.;
        bar.base_volume = 0.;
        bar.trades = 0;
        store
            .save_page(
                "BTCUSDT",
                bar.open_ts_us,
                bar.open_ts_us + MINUTE_US,
                &[bar],
            )
            .unwrap();
        assert_eq!(
            store
                .window_prices("BTCUSDT", start, model)
                .unwrap()
                .unwrap()
                .priced_sample_count(),
            59
        );
        let deltas = (0..count)
            .map(|i| VirtualDelta {
                execution_model: ExecutionModel::StrategyTwap([60, 5, 44, 12][i % 4]),
                source_id: "s".into(),
                binding_name: format!("b{}", i % 7),
                strategy_name: "test".into(),
                symbol: "BTCUSDT".into(),
                venue: "binance-futures".into(),
                received_at_us: start + (i * 110 / count) as i64 * MINUTE_US,
                seq: i as u32,
                delta_qty: if i % 3 == 0 { -6. } else { 3. },
                fee_rate: 0.0001,
                legacy_fee: i % 4 == 1,
                archived_taker_fee_rate: None,
                target_signal: 0,
            })
            .collect::<Vec<_>>();
        let from = start + 20 * MINUTE_US + 1;
        let end = start + 153 * MINUTE_US;
        let cache = contributions::Cache::default();
        let compare = |stream, cached: bool| {
            let before = std::time::Instant::now();
            let mut output = TheoreticalNavTimeline::default();
            let fills = if stream {
                None
            } else {
                let mut expanded = Vec::new();
                for (index, d) in deltas.iter().enumerate() {
                    for slice in 0..d.execution_model.sample_count() {
                        let ts = d.slice_ts_us(slice);
                        if ts <= end {
                            expanded.push((ts, index, slice))
                        }
                    }
                }
                expanded.sort_unstable();
                eprintln!(
                    "expanded slices={} bytes={}",
                    expanded.len(),
                    std::mem::size_of_val(expanded.as_slice())
                );
                Some(expanded)
            };
            replay_timeline(
                &deltas,
                BTreeMap::new(),
                fills,
                &store,
                from,
                end,
                38,
                i64::MAX,
                false,
                cached.then_some(&cache),
                &mut output,
            )
            .unwrap();
            eprintln!(
                "stream={stream} cached={cached} delta_count={count} elapsed={:?}",
                before.elapsed()
            );
            output
        };
        let streamed = compare(true, false);
        assert_eq!(streamed.missing_price_count, 0);
        assert!(streamed.sampled);
        for _ in 0..if count > 1000 { 5 } else { 1 } {
            assert_eq!(streamed, compare(false, false));
            assert_eq!(streamed, compare(true, false));
            assert_eq!(streamed, compare(true, true));
            assert_eq!(streamed, compare(true, true));
        }
    }
    #[test]
    fn overlapping_schedules_preserve_fifo_carry_and_sampled_axis() {
        compare_sweep(120);
    }
    #[test]
    #[ignore = "timed execution schedule comparison"]
    fn benchmark_strategy_sweep() {
        compare_sweep(12_000);
    }
}
